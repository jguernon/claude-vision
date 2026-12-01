//! Fichiers générés par une session : ce que Claude Code a écrit ou modifié (outils
//! Write, Edit, MultiEdit, NotebookEdit), les images produites par une commande Bash,
//! et les chemins d'image cités dans ses réponses. Même détection que l'onglet
//! « Generated » de herdr (mods/image-view/gen.py).
//!
//! Le transcript se lit par morceaux : on garde où on s'est arrêté, donc une longue
//! session ne se relit pas en entier. Les sous-agents écrivent dans leurs propres
//! transcripts (`<session>/subagents/**/*.jsonl`), lus de la même façon.
use std::{
    collections::HashMap,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, UNIX_EPOCH},
};

use serde_json::Value;

const KEEP: usize = 80;
/// temps accordé par passage à la lecture des transcripts des sous-agents
const BUDGET: Duration = Duration::from_secs(6);
const MEDIA_EXT: [&str; 9] = ["png", "jpg", "jpeg", "gif", "webp", "bmp", "svg", "pdf", "mp4"];

#[derive(Clone)]
struct Touch {
    at: i64,
    tool: String,
}

#[derive(Default)]
struct Scan {
    off: u64,
    files: HashMap<String, Touch>,
}

pub struct GenFile {
    pub path: String,
    /// moment où Claude l'a touché (ms)
    pub at: i64,
    /// dernière modification sur le disque (ms)
    pub mtime: i64,
    pub size: u64,
    pub tool: String,
}

fn cache() -> &'static Mutex<HashMap<PathBuf, Scan>> {
    static C: OnceLock<Mutex<HashMap<PathBuf, Scan>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

fn home() -> String {
    std::env::var("HOME").unwrap_or_default()
}

fn expand_user(p: &str) -> String {
    if p == "~" {
        home()
    } else if let Some(rest) = p.strip_prefix("~/") {
        format!("{}/{rest}", home())
    } else {
        p.to_string()
    }
}

/// Chemin sans `.` ni `..` (sans toucher au disque).
fn normalize(p: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for c in p.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            c => parts.push(c),
        }
    }
    format!("/{}", parts.join("/"))
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Fin (en octets) de la première extension de média de `s` : `.png`, `.jpg`… suivie
/// d'une frontière de mot.
fn media_end(s: &str) -> Option<usize> {
    let lower = s.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find('.') {
        let dot = from + i;
        let rest = &lower[dot + 1..];
        for ext in MEDIA_EXT {
            if rest.starts_with(ext) && !rest[ext.len()..].chars().next().map(is_word).unwrap_or(false) {
                return Some(dot + 1 + ext.len());
            }
        }
        from = dot + 1;
    }
    None
}

fn unquote(s: &str) -> &str {
    s.trim_matches(|c| c == '"' || c == '\'')
}

/// Remplace `$VAR` / `${VAR}` par les valeurs posées dans la commande (`R="…"; S=…`) et `$HOME`.
fn expand_vars(cmd: &str) -> String {
    let mut env: HashMap<String, String> = HashMap::new();
    env.insert("HOME".into(), home());
    let chars: Vec<char> = cmd.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let at_start = i == 0 || chars[i - 1].is_whitespace() || ";&|(".contains(chars[i - 1]);
        if at_start && (chars[i].is_alphabetic() || chars[i] == '_') {
            let mut j = i;
            while j < chars.len() && is_word(chars[j]) {
                j += 1;
            }
            if j < chars.len() && chars[j] == '=' {
                let name: String = chars[i..j].iter().collect();
                let mut k = j + 1;
                let value: String = match chars.get(k) {
                    Some(&q) if q == '"' || q == '\'' => {
                        k += 1;
                        let s = k;
                        while k < chars.len() && chars[k] != q {
                            k += 1;
                        }
                        chars[s..k].iter().collect()
                    }
                    _ => {
                        let s = k;
                        while k < chars.len() && !chars[k].is_whitespace() && !";&|)".contains(chars[k]) {
                            k += 1;
                        }
                        chars[s..k].iter().collect()
                    }
                };
                env.insert(name, value);
                i = k;
                continue;
            }
            i = j.max(i + 1);
            continue;
        }
        i += 1;
    }
    let mut cur = cmd.to_string();
    for _ in 0..3 {
        // variables qui en utilisent d'autres
        let cs: Vec<char> = cur.chars().collect();
        let mut out = String::with_capacity(cur.len());
        let mut i = 0;
        while i < cs.len() {
            if cs[i] == '$' && i + 1 < cs.len() {
                let braced = cs[i + 1] == '{';
                let s = i + 1 + braced as usize;
                let mut j = s;
                while j < cs.len() && is_word(cs[j]) {
                    j += 1;
                }
                let closed = !braced || cs.get(j) == Some(&'}');
                if j > s && closed {
                    let name: String = cs[s..j].iter().collect();
                    if let Some(v) = env.get(&name) {
                        out.push_str(v);
                        i = j + braced as usize;
                        continue;
                    }
                }
            }
            out.push(cs[i]);
            i += 1;
        }
        if out == cur {
            break;
        }
        cur = out;
    }
    cur
}

/// Dossier du premier `cd` de la commande.
fn cd_target(cmd: &str) -> Option<String> {
    let mut from = 0;
    while let Some(i) = cmd[from..].find("cd") {
        let at = from + i;
        from = at + 2;
        let before = cmd[..at].trim_end();
        if !(before.is_empty() || before.ends_with(|c| ";&|(".contains(c))) {
            continue;
        }
        let rest = &cmd[at + 2..];
        if !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let rest = rest.trim_start();
        let dir = match rest.chars().next() {
            Some(q) if q == '"' || q == '\'' => rest[1..].split(q).next().unwrap_or(""),
            _ => rest.split(|c: char| c.is_whitespace() || ";&|".contains(c)).next().unwrap_or(""),
        };
        if !dir.is_empty() {
            return Some(dir.to_string());
        }
    }
    None
}

/// Chemins de média d'une commande Bash (capture, PIL, convert…).
fn bash_paths(cmd: &str, cwd: Option<&str>) -> Vec<String> {
    let cmd = expand_vars(cmd);
    let mut base = cwd.map(str::to_string).unwrap_or_else(home);
    if let Some(d) = cd_target(&cmd) {
        let d = expand_user(&d);
        base = if d.starts_with('/') { d } else { format!("{base}/{d}") };
    }
    let mut toks: Vec<String> = Vec::new();
    for tok in cmd.split(|c: char| c.is_whitespace() || "'\"=()<>|;&,".contains(c)) {
        if let Some(end) = media_end(tok) {
            toks.push(tok[..end].to_string());
        }
    }
    // entre guillemets, un chemin peut contenir des espaces (« Projects CODE »)
    for line in cmd.lines() {
        for q in ['"', '\''] {
            let mut parts = line.split(q);
            parts.next();
            while let Some(inside) = parts.next() {
                if parts.next().is_none() {
                    break; // guillemet jamais refermé
                }
                if media_end(inside).is_some() {
                    toks.push(inside.to_string());
                }
            }
        }
    }
    let mut out: Vec<String> = Vec::new();
    for tok in toks {
        let tok = expand_user(unquote(&tok));
        if tok.is_empty() || tok.contains('$') || tok.contains('*') {
            continue;
        }
        let p = normalize(&if tok.starts_with('/') { tok } else { format!("{base}/{tok}") });
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// Chemins absolus (ou `~/`) de média dans une réponse de Claude ; les espaces sont
/// permis tant que le chemin finit par une extension de média.
fn text_paths(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let mut i = 0;
        while i < line.len() {
            let Some(s) = line[i..].find(|c| c == '/' || c == '~') else { break };
            let start = i + s;
            let stop = line[start..].find(|c| "`'\"<>|*".contains(c)).map(|e| start + e).unwrap_or(line.len());
            match media_end(&line[start..stop]) {
                Some(end) => {
                    let p = expand_user(line[start..start + end].trim());
                    if p.starts_with('/') {
                        let p = normalize(&p);
                        if !out.contains(&p) {
                            out.push(p);
                        }
                    }
                    i = start + end;
                }
                None => i = start + 1,
            }
        }
    }
    out
}

/// Ajoute à `scan` les fichiers touchés depuis `scan.off` ; la ligne incomplète attend.
fn scan_file(path: &Path, scan: &mut Scan) {
    let Ok(mut f) = std::fs::File::open(path) else { return };
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    if scan.off > size {
        *scan = Scan::default(); // transcript réécrit : on relit tout
    }
    if scan.off == size || f.seek(SeekFrom::Start(scan.off)).is_err() {
        return;
    }
    let mut data = Vec::new();
    if f.read_to_end(&mut data).is_err() {
        return;
    }
    let Some(end) = data.iter().rposition(|b| *b == b'\n') else { return };
    for line in data[..end].split(|b| *b == b'\n') {
        if memchr::memmem::find(line, b"\"tool_use\"").is_none() && memchr::memmem::find(line, b"\"assistant\"").is_none() {
            continue;
        }
        let Ok(o) = serde_json::from_slice::<Value>(line) else { continue };
        let Some(content) = o["message"]["content"].as_array() else { continue };
        let at = o["timestamp"].as_str().and_then(crate::transcript::parse_ts).unwrap_or(0);
        for c in content {
            match c["type"].as_str() {
                Some("text") if o["type"] == "assistant" => {
                    // un chemin seulement cité ne remplace pas une écriture
                    for p in text_paths(c["text"].as_str().unwrap_or("")) {
                        scan.files.entry(p).or_insert(Touch { at, tool: "Text".into() });
                    }
                }
                Some("tool_use") => {
                    let name = c["name"].as_str().unwrap_or("");
                    let input = &c["input"];
                    if name == "Bash" {
                        for p in bash_paths(input["command"].as_str().unwrap_or(""), o["cwd"].as_str()) {
                            scan.files.insert(p, Touch { at, tool: "Bash".into() });
                        }
                    } else if matches!(name, "Write" | "Edit" | "MultiEdit" | "NotebookEdit") {
                        if let Some(p) = input["file_path"].as_str().or_else(|| input["notebook_path"].as_str()) {
                            scan.files.insert(p.to_string(), Touch { at, tool: name.to_string() });
                        }
                    }
                }
                _ => {}
            }
        }
    }
    scan.off += end as u64 + 1;
}

fn jsonl_under(dir: &Path, out: &mut Vec<PathBuf>, depth: u8) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            if depth < 4 {
                jsonl_under(&p, out, depth + 1);
            }
        } else if p.extension().map(|x| x == "jsonl").unwrap_or(false) {
            out.push(p);
        }
    }
}

fn mtime_ms(p: &Path) -> i64 {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Fichiers générés par la session de ce transcript, du plus récent au plus ancien.
pub fn files(transcript: &Path) -> Vec<GenFile> {
    let deadline = Instant::now() + BUDGET;
    let mut cache = cache().lock().unwrap_or_else(|e| e.into_inner());
    let mut all: HashMap<String, Touch> = HashMap::new();
    let main = cache.entry(transcript.to_path_buf()).or_default();
    scan_file(transcript, main);
    all.extend(main.files.iter().map(|(k, v)| (k.clone(), v.clone())));
    let mut subs = Vec::new();
    jsonl_under(&transcript.with_extension("").join("subagents"), &mut subs, 0);
    subs.sort_by_key(|p| std::cmp::Reverse(mtime_ms(p)));
    for sp in subs {
        if Instant::now() < deadline {
            scan_file(&sp, cache.entry(sp.clone()).or_default()); // sinon : au prochain passage
        }
        let Some(s) = cache.get(&sp) else { continue };
        for (p, e) in &s.files {
            // le plus récent gagne ; un chemin seulement cité (Text) ne remplace pas une écriture
            let keep = match all.get(p) {
                None => true,
                Some(old) => e.tool != "Text" && (old.tool == "Text" || e.at >= old.at),
            };
            if keep {
                all.insert(p.clone(), e.clone());
            }
        }
    }
    drop(cache);
    let mut out: Vec<GenFile> = all
        .into_iter()
        .filter_map(|(path, e)| {
            let md = std::fs::metadata(&path).ok()?;
            if !md.is_file() {
                return None;
            }
            let mtime = mtime_ms(Path::new(&path));
            if e.tool == "Bash" && mtime < e.at - 5000 {
                return None; // seulement lue par la commande, pas faite
            }
            Some(GenFile { path, at: e.at, mtime, size: md.len(), tool: e.tool })
        })
        .collect();
    out.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| a.path.cmp(&b.path)));
    out.truncate(KEEP);
    out
}

/// Type MIME d'un fichier à montrer sur le téléphone, par son extension.
pub fn mime(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "mp4" => "video/mp4",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bash_finds_media() {
        let p = bash_paths("cd /tmp/x && convert a.png -resize 50% out/b.JPG; echo done", Some("/home/u"));
        assert_eq!(p, vec!["/tmp/x/a.png", "/tmp/x/out/b.JPG"]);
        let p = bash_paths("D=\"/a/My Dir\"; grim \"$D/shot 1.png\" && cp x.pngs y", Some("/w"));
        assert!(p.contains(&"/a/My Dir/shot 1.png".to_string()), "{p:?}");
        assert!(!p.iter().any(|x| x.ends_with("x.pngs")));
        assert_eq!(bash_paths("python3 r.py --out=../o.webp", Some("/w/a")), vec!["/w/o.webp"]);
    }

    #[test]
    fn text_finds_media() {
        let p = text_paths("Voir `/tmp/a b/c.png` et /x/y.svg, puis rien.txt\nhttp non");
        assert_eq!(p, vec!["/tmp/a b/c.png", "/x/y.svg"]);
    }
}
