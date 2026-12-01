//! Registre des sessions Claude Code vivantes : `<config>/sessions/<pid>.json`.
use std::{
    fs,
    path::{Path, PathBuf},
};

use serde_json::Value;

use crate::accounts::Account;

#[derive(Clone, Debug)]
pub struct SessionInfo {
    pub pid: u32,
    pub id: String,
    /// 8 premiers caractères de l'identifiant
    pub short: String,
    pub cwd: String,
    pub project: String,
    pub name: String,
    /// nom de remplacement de Claude Code (dossier + 2 caractères, `nameSource: "derived"`)
    /// ou absent : sessions lancées dans un terminal (herdr, VSCodium…). Le vrai titre,
    /// celui de l'onglet, est alors dans le transcript (lignes `ai-title`).
    pub name_derived: bool,
    pub busy: bool,
    pub kind: String,
    pub version: String,
    pub started_at_ms: i64,
    pub updated_at_ms: i64,
    pub account: usize,
    /// identifiant Remote Control (claude.ai/code/…), si la session est reliée
    pub bridge: Option<String>,
    /// terminal herdr qui fait tourner la session (`t23`…), lu dans son environnement
    pub herdr: Option<String>,
    /// instance herdr (`HC_SESSION` : « chrono »…) ; absent = instance par défaut
    pub herdr_session: Option<String>,
}

/// `HC_TERMINAL_ID` du processus : la session tourne dans un terminal herdr.
fn herdr_terminal(pid: u32) -> Option<String> {
    herdr_env(pid, b"HC_TERMINAL_ID=")
}

/// `HC_SESSION` du processus : instance herdr (herdr-chrono → « chrono »). Sans elle,
/// herdr-core parle à l'instance par défaut et ne trouve pas le terminal.
fn herdr_session(pid: u32) -> Option<String> {
    herdr_env(pid, b"HC_SESSION=")
}

fn herdr_env(pid: u32, key: &[u8]) -> Option<String> {
    let env = fs::read(format!("/proc/{pid}/environ")).ok()?;
    env.split(|b| *b == 0)
        .find_map(|kv| kv.strip_prefix(key))
        .and_then(|v| std::str::from_utf8(v).ok())
        .filter(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '/' || c == '-' || c == '_'))
        .map(str::to_string)
}

pub fn scan(accounts: &[Account]) -> Vec<SessionInfo> {
    let mut out = Vec::new();
    for (ai, acc) in accounts.iter().enumerate() {
        let Ok(rd) = fs::read_dir(acc.dir.join("sessions")) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("json") {
                continue;
            }
            let Ok(txt) = fs::read_to_string(&p) else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<Value>(&txt) else {
                continue;
            };
            let Some(pid) = v["pid"].as_u64() else {
                continue;
            };
            if !alive(pid as u32, v["procStart"].as_str()) {
                continue;
            }
            let Some(id) = v["sessionId"].as_str() else {
                continue;
            };
            let cwd = v["cwd"].as_str().unwrap_or("").to_string();
            let project = Path::new(&cwd)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&cwd)
                .to_string();
            let raw_name = v["name"].as_str().filter(|s| !s.trim().is_empty());
            let name_derived = raw_name.is_none() || v["nameSource"].as_str() == Some("derived");
            let name = raw_name.map(|s| s.to_string()).unwrap_or_else(|| project.clone());
            out.push(SessionInfo {
                pid: pid as u32,
                id: id.to_string(),
                short: id.chars().take(8).collect(),
                cwd,
                project,
                name,
                name_derived,
                busy: v["status"].as_str() == Some("busy"),
                kind: v["kind"].as_str().unwrap_or("").to_string(),
                version: v["version"].as_str().unwrap_or("").to_string(),
                started_at_ms: v["startedAt"].as_i64().unwrap_or(0),
                updated_at_ms: v["statusUpdatedAt"]
                    .as_i64()
                    .or(v["updatedAt"].as_i64())
                    .unwrap_or(0),
                account: ai,
                herdr: herdr_terminal(pid as u32),
                herdr_session: herdr_session(pid as u32),
                bridge: v["bridgeSessionId"].as_str().filter(|s| !s.is_empty()).map(|s| s.to_string()),
            });
        }
    }
    out
}

/// Le processus existe et son instant de démarrage (champ 22 de /proc/pid/stat)
/// correspond à `procStart`, sinon le fichier est un reliquat.
fn alive(pid: u32, proc_start: Option<&str>) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(ps) = proc_start else {
        return true;
    };
    let after = stat.rsplit(')').next().unwrap_or("");
    after.split_whitespace().nth(19) == Some(ps)
}

/// Chemin du transcript JSONL d'une session : `<config>/projects/<slug>/<id>.jsonl`.
pub fn transcript_path(account_dir: &Path, cwd: &str, id: &str) -> Option<PathBuf> {
    let slug: String = cwd
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let projects = account_dir.join("projects");
    let p = projects.join(&slug).join(format!("{id}.jsonl"));
    if p.is_file() {
        return Some(p);
    }
    // repli : chercher dans tous les projets du compte
    for e in fs::read_dir(&projects).ok()?.flatten() {
        let p = e.path().join(format!("{id}.jsonl"));
        if p.is_file() {
            return Some(p);
        }
    }
    None
}
