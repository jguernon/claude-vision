//! Suit l'onglet actif des fenêtres Herdr : quand on change d'onglet (ou de volet) dans
//! Herdr, Claude Vision choisit la session Claude Code qui tourne dans ce terminal.
//!
//! Chaque fenêtre Herdr a son dossier (`~/.config/herdr-app`, `~/.config/herdr-chrono`…)
//! avec un socket `herdr-app.sock`. `herdr-app status` (quelques ms) donne le volet actif ;
//! seulement quand il change, `herdr-app ls` donne le terminal de ce volet (`t9z`).
//! Le dossier `herdr-<nom>` qui contient `hc-session` est l'instance `HC_SESSION=<nom>`.

use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

/// Terminal devenu actif dans une fenêtre Herdr.
pub struct Focus {
    /// instance herdr-core (`HC_SESSION`) ; `None` = instance par défaut
    pub session: Option<String>,
    pub terminal: String,
}

const EVERY: Duration = Duration::from_millis(400);

fn herdr_app() -> PathBuf {
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".local/bin/herdr-app"))
        .filter(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("herdr-app"))
}

/// Dossiers de fenêtres Herdr ouvertes (celles dont le socket existe).
fn homes() -> Vec<(PathBuf, Option<String>)> {
    let Some(cfg) = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
    else {
        return Vec::new();
    };
    let Ok(rd) = std::fs::read_dir(&cfg) else {
        return Vec::new();
    };
    let mut v = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !name.starts_with("herdr") {
            continue;
        }
        let dir = e.path();
        if !dir.join("herdr-app.sock").exists() {
            continue;
        }
        let session = std::fs::read_to_string(dir.join("hc-session"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        v.push((dir, session));
    }
    v
}

/// `herdr-app <args>` pour la fenêtre de `home`, 2 s au plus.
fn run(home: &Path, args: &[&str]) -> Option<Value> {
    let mut child = Command::new(herdr_app())
        .args(args)
        .env("HERDR_APP_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() < Duration::from_secs(2) => thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let out = child.wait_with_output().ok()?;
    serde_json::from_slice(&out.stdout).ok()
}

/// Terminal du volet `pane`, d'après `herdr-app ls`.
fn terminal_of(home: &Path, pane: &str) -> Option<String> {
    let ls = run(home, &["ls"])?;
    for sp in ls["spaces"].as_array()? {
        for tab in sp["tabs"].as_array().into_iter().flatten() {
            for t in tab["terminals"].as_array().into_iter().flatten() {
                if t["pane"].as_str() == Some(pane) {
                    return t["terminal"].as_str().map(str::to_string);
                }
            }
        }
    }
    None
}

/// Lance la surveillance ; chaque changement de terminal actif arrive sur le canal.
pub fn spawn() -> mpsc::Receiver<Focus> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        // dernier volet vu par fenêtre : le premier passage sert de référence, sans rien
        // envoyer, pour ne pas changer la session choisie au démarrage de Claude Vision
        let mut last: Vec<(PathBuf, String)> = Vec::new();
        let mut homes_at = Instant::now() - Duration::from_secs(60);
        let mut list = Vec::new();
        loop {
            if homes_at.elapsed() > Duration::from_secs(10) {
                list = homes();
                homes_at = Instant::now();
            }
            for (home, session) in &list {
                let Some(st) = run(home, &["status"]) else {
                    continue;
                };
                let Some(pane) = st["focused_pane"].as_str() else {
                    continue;
                };
                let prev = last.iter_mut().find(|(h, _)| h == home);
                let changed = match prev {
                    Some((_, p)) if p == pane => false,
                    Some((_, p)) => {
                        *p = pane.to_string();
                        true
                    }
                    None => {
                        last.push((home.clone(), pane.to_string()));
                        false
                    }
                };
                if !changed {
                    continue;
                }
                // terminal distant (« machine/t1 ») : pas une session de cet ordinateur
                if let Some(terminal) = terminal_of(home, pane).filter(|t| !t.contains('/')) {
                    if tx.send(Focus { session: session.clone(), terminal }).is_err() {
                        return;
                    }
                }
            }
            thread::sleep(EVERY);
        }
    });
    rx
}
