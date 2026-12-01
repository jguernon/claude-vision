//! Mise en page étroite (téléphone, environ 40 à 79 colonnes) de l'écran
//! principal : les panneaux sont empilés en colonne, sans pied de page de
//! touches (l'app web a ses propres boutons).
use ratatui::{buffer::Buffer, layout::Rect};

use crate::{
    ega::*,
    i18n::t,
    quota::fmt_reset,
    state::{App, FlowEntry},
    transcript::{Dir, Kind},
    ui::{agents_panel, bar, hline, seg, sessions_panel, st, stb, Cv, Seg},
    util::*,
};

pub const MIN_W: u16 = 34;
pub const MIN_H: u16 = 24;

struct NarrowGeo {
    sess_y: u16,
    sess_rows: u16,
    first: usize,
    agents_y: u16,
    agents_rows: u16,
    flux_y: u16,
    flux_rows: u16,
    quota_y: u16,
    quota_rows: u16,
}

fn quota_lines(app: &App) -> u16 {
    app.visible_accounts()
        .iter()
        .map(|&i| app.quotas.get(i).and_then(|q| q.as_ref()).map(|q| q.windows.len().max(1)).unwrap_or(1) as u16)
        .sum::<u16>()
        .max(1)
}

fn geo(app: &App, h: u16) -> NarrowGeo {
    let quota_rows = quota_lines(app);
    // en-tête, 4 bordures (sessions, agents, flux, quota), bordure du bas
    let fixed = 1 + 4 + 1 + quota_rows;
    let free = h.saturating_sub(fixed);
    let sess_rows = ((app.sessions.len().max(1) as u16) * 2).min(8).min(free / 3).max(2);
    let agents_rows = 4u16.min(free.saturating_sub(sess_rows) / 3).max(1);
    let flux_rows = free.saturating_sub(sess_rows + agents_rows).max(1);
    let visible = (sess_rows / 2).max(1) as usize;
    let first = if app.selected >= visible { app.selected + 1 - visible } else { 0 };
    let sess_y = 2;
    let agents_y = sess_y + sess_rows + 1;
    let flux_y = agents_y + agents_rows + 1;
    let quota_y = flux_y + flux_rows + 1;
    NarrowGeo { sess_y, sess_rows, first, agents_y, agents_rows, flux_y, flux_rows, quota_y, quota_rows }
}

/// Session sous la ligne `row` d'un écran étroit de hauteur `h`, s'il y en a une.
pub fn session_at(app: &App, h: u16, row: u16) -> Option<usize> {
    let g = geo(app, h);
    if row < g.sess_y || row >= g.sess_y + g.sess_rows {
        return None;
    }
    let idx = g.first + ((row - g.sess_y) / 2) as usize;
    (idx < app.sessions.len()).then_some(idx)
}

fn side_borders(cv: &mut Cv, y0: u16, rows: u16) {
    let w = cv.w;
    for y in y0..y0 + rows {
        cv.put(0, y, "║", st(LGRAY), w);
        cv.put(w - 1, y, "║", st(LGRAY), w);
    }
}

pub fn draw_main(buf: &mut Buffer, area: Rect, app: &App, tick: u64) {
    let mut cv = Cv { buf, w: area.width, h: area.height };
    let (w, h) = (cv.w, cv.h);
    for y in 0..h {
        cv.fill(0, y, w, " ", st(LGRAY), w);
    }
    if w < MIN_W || h < MIN_H {
        cv.put(0, 0, t("écran trop petit", "screen too small"), st(YELLOW), w);
        return;
    }
    let g = geo(app, h);
    header(&mut cv, app);

    hline(&mut cv, 1, '╔', '╗', &[(1, "SESSIONS")], None);
    side_borders(&mut cv, g.sess_y, g.sess_rows);
    sessions_panel(&mut cv, app, g.sess_y, g.sess_rows, 1, w - 2, g.first);

    hline(&mut cv, g.agents_y - 1, '╠', '╣', &[(1, "AGENTS")], None);
    side_borders(&mut cv, g.agents_y, g.agents_rows);
    agents_panel(&mut cv, app, g.agents_y, g.agents_rows, 1, w - 2, tick);

    hline(&mut cv, g.flux_y - 1, '╠', '╣', &[(1, t("FLUX", "FLOW"))], None);
    side_borders(&mut cv, g.flux_y, g.flux_rows);
    let entries = visible_flow(app, g.flux_rows as usize);
    if entries.is_empty() {
        cv.put(2, g.flux_y, t("en attente d'événements…", "waiting for events…"), st(DGRAY), w - 1);
    }
    for (i, e) in entries.iter().enumerate() {
        cv.segs(1, g.flux_y + i as u16, &event_line(e, true), w - 1);
    }

    hline(&mut cv, g.quota_y - 1, '╠', '╣', &[(1, "QUOTA")], None);
    side_borders(&mut cv, g.quota_y, g.quota_rows);
    quotas(&mut cv, app, g.quota_y, 1, w - 2);

    let yb = g.quota_y + g.quota_rows;
    if yb < h {
        cv.fill(0, yb, w, "═", st(LGRAY), w);
        cv.put(0, yb, "╚", st(LGRAY), w);
        cv.put(w - 1, yb, "╝", st(LGRAY), w);
    }
}

fn header(cv: &mut Cv, app: &App) {
    let w = cv.w;
    let bg = crate::profile::accent();
    cv.fill(0, 0, w, " ", stb(WHITE, bg), w);
    let mut left: Vec<Seg> = vec![
        (" ▌".into(), stb(WHITE, bg)),
        ("CLAUDE·VISION".into(), stb(YELLOW, bg)),
        ("▐ ".into(), stb(WHITE, bg)),
    ];
    if let Some(i) = app.account_filter.filter(|i| *i < app.accounts.len()) {
        left.push((app.accounts[i].label.trim_start_matches("Claude ").to_string(), stb(ACCOUNT_COLORS[i % ACCOUNT_COLORS.len()], bg)));
    }
    let n = app.sessions.len();
    let b = app.busy_count();
    let right: Vec<Seg> = vec![
        (format!("{n}"), stb(LGREEN, bg)),
        (" · ".into(), stb(WHITE, bg)),
        (format!("{b}●"), stb(YELLOW, bg)),
        (" ".into(), stb(WHITE, bg)),
    ];
    let rw: usize = right.iter().map(|(s, _)| width(s)).sum();
    cv.segs(0, 0, &left, w.saturating_sub(rw as u16 + 1));
    cv.segs(w.saturating_sub(rw as u16), 0, &right, w);
}

/// Derniers événements du flux (toutes les sessions affichées), du plus ancien au plus récent.
fn visible_flow(app: &App, rows: usize) -> Vec<&FlowEntry> {
    let mut out: Vec<&FlowEntry> = app.flow.iter().rev().take(rows).collect();
    out.reverse();
    out
}

/// Ligne d'événement compacte : « 17:35:42 ● ──▶ Bash      Run the tests ».
/// `src_dot` : point coloré de la source (jaune : session principale, cyan : agent).
pub(crate) fn event_line(e: &FlowEntry, src_dot: bool) -> Vec<Seg> {
    let ev = &e.ev;
    let (arrow, arrow_c) = match ev.dir {
        Dir::Out => ("──▶", LCYAN),
        Dir::In => ("◀──", LMAGENTA),
    };
    let label = match ev.kind {
        Kind::Tool | Kind::Result | Kind::Error => ev.name.clone(),
        _ => ev.kind.label().to_string(),
    };
    let label_c = match ev.kind {
        Kind::Error => LRED,
        Kind::Prompt => YELLOW,
        Kind::Agent => LCYAN,
        Kind::Notif => LGREEN,
        Kind::System => DGRAY,
        Kind::Think | Kind::Text => LGRAY,
        _ => WHITE,
    };
    let mut segs: Vec<Seg> = vec![seg(" ", LGRAY), seg(hhmmss(ev.ts_ms), DGRAY), seg(" ", LGRAY)];
    if src_dot {
        segs.push(seg("●", if e.agent.is_some() { LCYAN } else { YELLOW }));
        segs.push(seg(" ", LGRAY));
    }
    let note = if ev.note.is_empty() {
        match (ev.kind, ev.tokens) {
            (Kind::Think | Kind::Text, Some(tk)) => fmt_tokens(tk),
            _ => fmt_bytes(ev.bytes),
        }
    } else {
        ev.note.clone()
    };
    segs.extend([
        seg(arrow, arrow_c),
        seg(" ", LGRAY),
        seg(fit(&label, 9), label_c),
        seg(" ", LGRAY),
        seg(note, if ev.kind == Kind::Error { LRED } else { LGRAY }),
    ]);
    segs
}

fn quotas(cv: &mut Cv, app: &App, y0: u16, x0: u16, width: u16) {
    let lim = x0 + width;
    let mut y = y0;
    for i in app.visible_accounts() {
        let Some(q) = app.quotas.get(i).and_then(|q| q.as_ref()) else {
            cv.put(x0 + 1, y, t("… chargement", "… loading"), st(DGRAY), lim);
            y += 1;
            continue;
        };
        if q.windows.is_empty() {
            cv.put(x0 + 1, y, &q.error.clone().unwrap_or_else(|| "—".into()), st(if q.error.is_some() { LRED } else { DGRAY }), lim);
            y += 1;
            continue;
        }
        // libellé 8 · barre · « 100% » · « ↻ 1j 13h »
        let bar_w = (width as usize).saturating_sub(1 + 8 + 1 + 5 + 3 + 8).max(4);
        for w in &q.windows {
            let mut l: Vec<Seg> = vec![seg(" ", LGRAY), seg(fit(&crate::quota::window_label(&w.label), 8), LGRAY), seg(" ", LGRAY)];
            l.extend(bar(w.pct, bar_w));
            l.push(seg(format!(" {:>3}%", w.pct.round() as i64), WHITE));
            l.push(seg(" ↻ ", DGRAY));
            l.push(seg(fmt_reset(w.resets_at), LGRAY));
            cv.segs(x0, y, &l, lim);
            y += 1;
        }
    }
}
