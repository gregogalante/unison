//! Logica di Unison: archivio di skill e system prompt, allineato su tutti i provider.
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

mod backup;
mod headroom;
mod items;
use backup::{backup_archive, backup_file, backup_skill};

static LOCK: Mutex<()> = Mutex::new(());
const MARKER: &str = ".unison";
const SRC_FILE: &str = ".unison-source.json";
const BEGIN: &str = "<!-- UNISON:BEGIN (gestito da Unison: non modificare a mano, usa l'app) -->";
const END: &str = "<!-- UNISON:END -->";

/// (id, etichetta, cartella skill, file istruzioni globali) — relativi alla home
const PROVIDERS: [(&str, &str, &str, &str); 4] = [
    (
        "claudeAgent",
        "Claude Code",
        ".claude/skills",
        ".claude/CLAUDE.md",
    ),
    (
        "antigravity",
        "Antigravity",
        ".gemini/config/skills",
        ".gemini/GEMINI.md",
    ),
    (
        "opencode",
        "OpenCode",
        ".agents/skills",
        ".config/opencode/AGENTS.md",
    ),
    ("codex", "Codex", ".agents/skills", ".codex/AGENTS.md"),
];

fn home() -> PathBuf {
    PathBuf::from(
        std::env::var("UNISON_HOME")
            .or_else(|_| std::env::var("HOME"))
            .expect("HOME non impostata"),
    )
}
fn data_dir() -> PathBuf {
    home().join("Library/Application Support/Unison")
}
fn skills_dir() -> PathBuf {
    data_dir().join("skills")
}
fn backups_dir() -> PathBuf {
    data_dir().join("backups")
}

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default, rename_all = "camelCase")]
struct State {
    enabled_skills: Vec<String>,
    active_prompt: Option<String>,
    /// override per provider: provider -> skill -> attiva/disattiva (assente = segue l'interruttore globale)
    overrides: BTreeMap<String, BTreeMap<String, bool>>,
    /// override del prompt per provider: id prompt, oppure "" = nessun prompt (assente = segue il globale)
    prompt_overrides: BTreeMap<String, String>,
    /// skill/plugin che l'utente ha spento su un provider (provider -> id)
    disabled: BTreeMap<String, Vec<String>>,
    /// comandi, subagent e server MCP: tipo -> nome -> dove sono attivi
    items: BTreeMap<String, BTreeMap<String, items::Activation>>,
    /// parte legata a questo Mac: sta in local.json, fuori dal backup su Git.
    /// In lettura accetta ancora i campi che la 1.0.0 teneva in state.json.
    #[serde(flatten, skip_serializing)]
    local: Local,
}
#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default, rename_all = "camelCase")]
struct Local {
    targets: BTreeMap<String, bool>,
    /// timestamp (secondi) dell'ultimo sync che ha modificato qualcosa o richiesto a mano
    last_sync: u64,
    /// ultimo insieme di id che Unison ha scritto nelle config del provider (per poterli ripristinare)
    applied: BTreeMap<String, Vec<String>>,
    /// impronta di ciò che Unison ha scritto: provider -> "tipo/nome" -> hash
    deployed: BTreeMap<String, BTreeMap<String, String>>,
}
#[derive(Serialize, Deserialize, Clone)]
struct Prompt {
    name: String,
    text: String,
}

fn read(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok()
}
/// None se il file non esiste; errore se c'è ma non si legge (mai scambiarlo per vuoto).
fn read_opt(p: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(p) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {}", p.display(), e)),
    }
}
fn write(p: &Path, t: impl AsRef<[u8]>) -> Result<(), String> {
    write_mode(p, t, None)
}
/// Scrittura atomica: segue i collegamenti simbolici e conserva i permessi del file esistente.
fn write_mode(p: &Path, t: impl AsRef<[u8]>, mode: Option<u32>) -> Result<(), String> {
    let p = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if let Some(d) = p.parent() {
        fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let mode = mode.or_else(|| {
        fs::metadata(&p)
            .ok()
            .map(|m| m.permissions().mode() & 0o777)
    });
    let tmp = p.with_extension("tmp-unison");
    let _ = fs::remove_file(&tmp);
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode.unwrap_or(0o644))
        .open(&tmp)
        .map_err(|e| e.to_string())?;
    f.write_all(t.as_ref()).map_err(|e| e.to_string())?;
    if let Some(m) = mode {
        fs::set_permissions(&tmp, fs::Permissions::from_mode(m)).map_err(|e| e.to_string())?;
    }
    fs::rename(&tmp, &p).map_err(|e| e.to_string())
}

/// File dell'archivio: se uno è illeggibile ci si ferma, altrimenti il salvataggio
/// successivo lo sostituirebbe con dati vuoti.
const STORES: [&str; 6] = [
    "state.json",
    "local.json",
    "prompts.json",
    "settings.json",
    items::MCP_FILE,
    items::SECRETS_FILE,
];
fn store_valid(name: &str, text: &str) -> bool {
    match name {
        "state.json" => serde_json::from_str::<State>(text).is_ok(),
        "local.json" => serde_json::from_str::<Local>(text).is_ok(),
        "prompts.json" => serde_json::from_str::<BTreeMap<String, Prompt>>(text).is_ok(),
        "settings.json" => serde_json::from_str::<Settings>(text).is_ok(),
        _ => items::store_valid(name, text),
    }
}
fn check_stores() -> Result<(), String> {
    for name in STORES {
        let p = data_dir().join(name);
        let Ok(raw) = fs::read(&p) else {
            read_opt(&p)?;
            continue;
        };
        if std::str::from_utf8(&raw).is_ok_and(|t| store_valid(name, t)) {
            continue;
        }
        let tag = format!("{:x}", Sha256::digest(&raw));
        let copy = backups_dir().join(format!("corrupt-{}-{}", name, &tag[..10]));
        write_mode(&copy, raw, Some(0o600))?;
        return Err(format!(
            "File dell'archivio danneggiato: {name}. Unison si è fermato per non perdere dati; una copia è nei backup."
        ));
    }
    Ok(())
}
/// Recupera un file danneggiato: ultima versione salvata su Git, altrimenti si riparte da vuoto.
fn reset_store(name: &str) -> Result<(), String> {
    let p = data_dir().join(name);
    if !STORES.contains(&name) || read(&p).is_some_and(|t| store_valid(name, &t)) {
        return Err("Nome non valido".into());
    }
    match git(&["show", &format!("HEAD:{name}")]) {
        Ok(t) if store_valid(name, &t) => return write(&p, t),
        _ => fs::remove_file(&p).map_err(|e| e.to_string())?,
    }
    rebuild_from_providers(name)
}
/// Dopo un riavvio da vuoto il Sync toglierebbe dai provider tutto ciò che non risulta più attivo:
/// si riparte invece da ciò che è già distribuito.
fn rebuild_from_providers(name: &str) -> Result<(), String> {
    let mut st = load_state();
    match name {
        "state.json" => {
            st.enabled_skills = list_skills(&st)
                .iter()
                .map(|x| s(x, "slug").to_string())
                .filter(|n| {
                    PROVIDERS
                        .iter()
                        .any(|p| home().join(p.2).join(n).join(MARKER).is_file())
                })
                .collect();
            st.active_prompt = load_prompts()
                .into_iter()
                .find(|(_, p)| {
                    PROVIDERS
                        .iter()
                        .any(|t| prompt_state(&home().join(t.3), Some(&p.text)) == "ok")
                })
                .map(|(id, _)| id);
            items::enable_deployed(&mut st);
        }
        // le voci restano nei provider come non gestite e si possono reimportare
        items::MCP_FILE => {
            for m in st.local.deployed.values_mut() {
                m.retain(|k, _| !k.starts_with("mcp/"));
            }
        }
        _ => return Ok(()),
    }
    save_state(&st)
}

fn load_state() -> State {
    let mut s: State = read(&data_dir().join("state.json"))
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    if let Some(l) =
        read(&data_dir().join("local.json")).and_then(|t| serde_json::from_str(&t).ok())
    {
        s.local = l;
    }
    s
}
fn save_state(s: &State) -> Result<(), String> {
    // prima la parte locale: senza, i campi migrati da state.json andrebbero persi
    save_local(&s.local)?;
    write(
        &data_dir().join("state.json"),
        serde_json::to_string_pretty(s).unwrap(),
    )
}
fn save_local(l: &Local) -> Result<(), String> {
    write(
        &data_dir().join("local.json"),
        serde_json::to_string_pretty(l).unwrap(),
    )
}
fn load_prompts() -> BTreeMap<String, Prompt> {
    read(&data_dir().join("prompts.json"))
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}
fn save_prompts(p: &BTreeMap<String, Prompt>) -> Result<(), String> {
    write(
        &data_dir().join("prompts.json"),
        serde_json::to_string_pretty(p).unwrap(),
    )
}

fn valid_slug(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-' || *c == b'_')
}

/// Frontmatter minimale: scalari e blocchi > | . None se manca il blocco ---.
fn frontmatter(text: &str) -> Option<BTreeMap<String, String>> {
    let re = Regex::new(r"(?s)^---[ \t]*\r?\n(.*?)\r?\n---").unwrap();
    let body = re.captures(text)?.get(1)?.as_str().to_string();
    let kv = Regex::new(r"^([A-Za-z0-9_-]+):\s*(.*)$").unwrap();
    let lines: Vec<&str> = body.lines().collect();
    let mut out = BTreeMap::new();
    let mut i = 0;
    while i < lines.len() {
        if let Some(c) = kv.captures(lines[i]) {
            let (k, v) = (c[1].to_string(), c[2].trim().to_string());
            if matches!(v.as_str(), ">" | ">-" | "|" | "|-") {
                let mut buf = vec![];
                i += 1;
                while i < lines.len() && (lines[i].starts_with(' ') || lines[i].trim().is_empty()) {
                    if !lines[i].trim().is_empty() {
                        buf.push(lines[i].trim().to_string());
                    }
                    i += 1;
                }
                out.insert(k, buf.join(" "));
                continue;
            }
            // scalare su più righe: le righe rientrate continuano il valore
            let mut v = v;
            while !v.is_empty()
                && !v.starts_with(['[', '{'])
                && lines
                    .get(i + 1)
                    .is_some_and(|l| l.starts_with(' ') && !l.trim().is_empty())
            {
                i += 1;
                v = format!("{} {}", v, lines[i].trim());
            }
            let plain = || v.trim_matches(|c| c == '"' || c == '\'').to_string();
            out.insert(
                k,
                serde_json::from_str::<String>(&v).unwrap_or_else(|_| plain()),
            );
        }
        i += 1;
    }
    Some(out)
}

fn skip_name(n: &str, is_dir: bool) -> bool {
    n == ".DS_Store"
        || n == MARKER
        || n == SRC_FILE
        || (is_dir && (n.starts_with('.') || n == "__pycache__"))
}

fn collect(dir: &Path, base: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let n = e.file_name().to_string_lossy().to_string();
        if skip_name(&n, ft.is_dir()) {
            continue;
        }
        if ft.is_dir() {
            collect(&p, base, out)
        } else {
            out.push((
                p.strip_prefix(base).unwrap().to_string_lossy().to_string(),
                p,
            ))
        }
    }
}
fn dir_hash(d: &Path) -> String {
    let mut files = vec![];
    collect(d, d, &mut files);
    files.sort();
    let mut h = Sha256::new();
    for (rel, p) in files {
        h.update(rel.as_bytes());
        h.update(fs::read(p).unwrap_or_default());
    }
    format!("{:x}", h.finalize())
}
fn copy_dir(src: &Path, dst: &Path) -> Result<(), String> {
    let mut files = vec![];
    collect(src, src, &mut files);
    fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for (rel, p) in files {
        let t = dst.join(rel);
        if let Some(d) = t.parent() {
            fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        fs::copy(p, t).map_err(|e| e.to_string())?;
    }
    Ok(())
}
/// Cartella temporanea accanto a `dst`: si prepara lì e si scambia solo a copia riuscita.
fn staging(dst: &Path) -> Result<PathBuf, String> {
    let name = dst.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dst.with_file_name(format!(".{name}.tmp-unison"));
    if tmp.symlink_metadata().is_ok() {
        fs::remove_dir_all(&tmp).map_err(|e| e.to_string())?;
    }
    Ok(tmp)
}
fn swap_in(tmp: &Path, dst: &Path) -> Result<(), String> {
    if dst.symlink_metadata().is_ok() {
        fs::remove_dir_all(dst).map_err(|e| e.to_string())?;
    }
    fs::rename(tmp, dst).map_err(|e| e.to_string())
}
fn write_marker(dir: &Path) -> Result<(), String> {
    write(
        &dir.join(MARKER),
        format!(
            "Gestita da Unison. Non modificare qui: modifica l'archivio nell'app.\nhash: {}\n",
            dir_hash(dir)
        ),
    )
}
/// Impronta registrata alla distribuzione (assente nelle copie fatte dalla 1.0.0).
fn marker_hash(dir: &Path) -> Option<String> {
    read(&dir.join(MARKER))?
        .lines()
        .find_map(|l| l.strip_prefix("hash: ").map(String::from))
}
fn deploy_skill(src: &Path, dst: &Path) -> Result<(), String> {
    let tmp = staging(dst)?;
    copy_dir(src, &tmp)?;
    write_marker(&tmp)?;
    swap_in(&tmp, dst)
}
/// Cartelle nascoste e collegamenti non vengono mai distribuiti: se ci sono li ha aggiunti qualcun altro.
fn has_extras(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|r| {
        r.flatten().any(|e| match e.file_type() {
            Ok(t) if t.is_symlink() => true,
            Ok(t) if t.is_dir() => {
                let n = e.file_name().to_string_lossy().to_string();
                n.starts_with('.') || (n != "__pycache__" && has_extras(&e.path()))
            }
            _ => false,
        })
    })
}
fn skill_state(dst: &Path, src: &Path) -> &'static str {
    if dst.symlink_metadata().is_err() {
        return "missing";
    }
    if dst.is_symlink() {
        return "conflict";
    }
    let (cur, same) = {
        let h = dir_hash(dst);
        let same = h == dir_hash(src);
        (h, same)
    };
    if !dst.join(MARKER).is_file() {
        // identica all'archivio (per esempio appena importata): Unison può prenderla in carico
        return if same && !has_extras(dst) {
            "outdated"
        } else {
            "conflict"
        };
    }
    match marker_hash(dst) {
        _ if same => "ok",
        Some(h) if h != cur => "modified",
        _ => "outdated",
    }
}
/// Salva una copia nel provider prima di sostituirla o toglierla, se contiene qualcosa
/// che non c'è già in archivio. Il ripristino la rimette in archivio.
fn backup_deployed(dst: &Path, tid: &str, slug: &str) -> Result<(), String> {
    let hash = dir_hash(dst);
    let archive = skills_dir().join(slug);
    let known = marker_hash(dst).as_ref() == Some(&hash) || hash == dir_hash(&archive);
    if known && !has_extras(dst) {
        return Ok(());
    }
    let owned = dst.join(MARKER).is_file();
    backup_skill(dst, tid, if owned { &archive } else { dst })
}
fn new_id() -> String {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "{:x}{:x}",
        ns & 0xffff_ffff_ffff,
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Un provider è "rilevato" se esiste la sua cartella di configurazione nella home.
fn detected() -> BTreeMap<String, bool> {
    PROVIDERS
        .iter()
        .map(|p| {
            (
                p.0.to_string(),
                home()
                    .join(p.3)
                    .parent()
                    .map(|d| d.is_dir())
                    .unwrap_or(false),
            )
        })
        .collect()
}
fn active_targets(s: &State) -> BTreeMap<String, bool> {
    let det = detected();
    PROVIDERS
        .iter()
        .map(|p| {
            (
                p.0.to_string(),
                *s.local.targets.get(p.0).unwrap_or(&det[p.0]),
            )
        })
        .collect()
}

fn list_skills(s: &State) -> Vec<Value> {
    let mut v = vec![];
    let Ok(rd) = fs::read_dir(skills_dir()) else {
        return v;
    };
    let mut names: Vec<_> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    for slug in names {
        if slug.starts_with('.') {
            continue;
        }
        let d = skills_dir().join(&slug);
        let Some(c) = read(&d.join("SKILL.md")) else {
            continue;
        };
        let fm = frontmatter(&c).unwrap_or_default();
        let mut extra: Vec<String> = fs::read_dir(&d)
            .map(|r| {
                r.flatten()
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .filter(|n| n != "SKILL.md" && !n.starts_with('.'))
                    .collect()
            })
            .unwrap_or_default();
        extra.sort();
        v.push(json!({"slug": slug, "name": fm.get("name").cloned().unwrap_or(slug.clone()), "description": fm.get("description").cloned().unwrap_or_default(),
            "content": c, "enabled": s.enabled_skills.contains(&slug), "extraFiles": extra}));
    }
    v
}

fn block_re() -> Regex {
    Regex::new(r"(?s)<!-- UNISON:BEGIN[^\n]*-->\n(.*?)\n<!-- UNISON:END -->\n*").unwrap()
}
fn prompt_state(path: &Path, desired: Option<&str>) -> &'static str {
    let cur = read(path);
    let m = cur
        .as_ref()
        .and_then(|c| block_re().captures(c).map(|x| x[1].trim().to_string()));
    match (desired, m) {
        (None, None) => "ok",
        (None, Some(_)) => "orphan",
        (Some(_), None) => "missing",
        (Some(d), Some(b)) => {
            if d.trim() == b {
                "ok"
            } else {
                "outdated"
            }
        }
    }
}

fn plan(s: &State) -> Vec<Value> {
    let act = active_targets(s);
    let prompts = load_prompts();
    let all: Vec<String> = list_skills(s)
        .iter()
        .map(|x| x["slug"].as_str().unwrap().to_string())
        .collect();
    let mut out = vec![];
    let eff: BTreeMap<&str, Vec<String>> = PROVIDERS
        .iter()
        .map(|p| {
            (
                p.0,
                if act[p.0] {
                    effective_skills(s, p.0, &all)
                } else {
                    vec![]
                },
            )
        })
        .collect();
    let union_for = |sk: &str| -> Vec<String> {
        let mut u: Vec<String> = vec![];
        for p in PROVIDERS.iter().filter(|p| p.2 == sk) {
            for x in &eff[p.0] {
                if !u.contains(x) {
                    u.push(x.clone());
                }
            }
        }
        u
    };
    let mut orphan_dirs: Vec<&str> = vec![];
    for (tid, _, sk, pr) in PROVIDERS {
        let on = act[tid];
        let sd = home().join(sk);
        let desired: Vec<String> = eff[tid].clone();
        let union = union_for(sk);
        for slug in &desired {
            let dst = sd.join(slug);
            let st = skill_state(&dst, &skills_dir().join(slug));
            out.push(json!({"target": tid, "kind": "skill", "slug": slug, "state": st}));
        }
        if let (Ok(rd), false) = (fs::read_dir(&sd), orphan_dirs.contains(&sk)) {
            orphan_dirs.push(sk);
            let mut names: Vec<_> = rd.flatten().collect();
            names.sort_by_key(|e| e.file_name());
            for e in names {
                let n = e.file_name().to_string_lossy().to_string();
                if !n.starts_with('.')
                    && !union.contains(&n)
                    && !e.path().is_symlink()
                    && e.path().join(MARKER).is_file()
                {
                    out.push(json!({"target": tid, "kind": "skill", "slug": n, "state": "orphan"}));
                }
            }
        }
        let ap = effective_prompt(s, tid, &prompts);
        let d = if on {
            ap.map(|p| p.text.as_str())
        } else {
            None
        };
        out.push(json!({"target": tid, "kind": "prompt", "slug": ap.map(|p| p.name.clone()).unwrap_or("—".into()), "state": prompt_state(&home().join(pr), d)}));
        let present = present_disabled(tid);
        let des = desired_disabled(s, tid, &act);
        let app = applied_set(s, tid);
        for id in &des {
            out.push(json!({"target": tid, "kind": "disable", "slug": id, "state": if present.contains(id) { "ok" } else { "missing" }}));
        }
        for id in app.difference(&des) {
            let pending = if tid == "antigravity" {
                !agy_explicit_true(id)
            } else {
                present.contains(id)
            };
            if pending {
                out.push(json!({"target": tid, "kind": "disable", "slug": id, "state": "orphan"}));
            }
        }
    }
    out.extend(items::plan(s, &act));
    out
}

fn apply_prompt(path: &Path, desired: Option<&str>) -> Result<(), String> {
    let cur = read_opt(path)?.unwrap_or_default();
    let rest = block_re()
        .replace(&cur, "")
        .trim_start_matches('\n')
        .to_string();
    let new = match desired {
        Some(d) => format!("{}\n{}\n{}\n\n{}", BEGIN, d.trim(), END, rest),
        None => rest,
    };
    if new.trim().is_empty() {
        if path.exists() {
            backup_file(path)?;
            fs::remove_file(path).map_err(|e| e.to_string())?;
        }
        return Ok(());
    }
    if new != cur {
        backup_file(path)?;
        write(path, format!("{}\n", new.trim_end_matches('\n')))?;
    }
    Ok(())
}

/// (provider, tipo, nome) che l'utente ha deciso di sovrascrivere
type Force = Vec<(String, String, String)>;

/// `focus`: durante una modifica puntuale si segnalano solo i problemi di quell'elemento;
/// None = segnalali tutti.
fn sync(s: &State, force: &Force, focus: Option<&str>) -> Value {
    let prompts = load_prompts();
    let act = active_targets(s);
    let (mut changed, mut skipped) = (0, vec![]);
    let pl = plan(s);
    let mut done: BTreeSet<(String, String)> = BTreeSet::new();
    for e in pl
        .iter()
        .filter(|e| e["kind"] == "skill" || e["kind"] == "prompt")
    {
        let tid = e["target"].as_str().unwrap();
        let (_, label, sk, pr) = *PROVIDERS.iter().find(|p| p.0 == tid).unwrap();
        let slug = e["slug"].as_str().unwrap();
        let st = e["state"].as_str().unwrap();
        let res: Result<(), String> = (|| {
            if e["kind"] == "skill" {
                let dst = home().join(sk).join(slug);
                let forced = force
                    .iter()
                    .any(|(t, k, sl)| t == tid && k == "skill" && sl == slug);
                let loud = focus.is_none_or(|f| f == slug);
                match st {
                    "conflict" | "modified" if !forced => {
                        if loud {
                            skipped.push(if st == "conflict" {
                                format!(
                                    "{}: la skill «{}» esiste già e non è gestita dall'app",
                                    label, slug
                                )
                            } else {
                                format!("{}: «{}» è stata modificata nel provider: scegli quale versione tenere", label, slug)
                            });
                        }
                    }
                    "missing" | "outdated" | "conflict" | "modified" => {
                        if done.insert((sk.to_string(), slug.to_string())) {
                            if st != "missing" {
                                backup_deployed(&dst, tid, slug)?;
                            }
                            deploy_skill(&skills_dir().join(slug), &dst)?;
                            changed += 1;
                        }
                    }
                    "orphan" => {
                        if done.insert((sk.to_string(), slug.to_string())) {
                            backup_deployed(&dst, tid, slug)?;
                            fs::remove_dir_all(&dst).map_err(|e| e.to_string())?;
                            changed += 1;
                        }
                    }
                    // allineata ma con impronta vecchia o assente: aggiornala
                    _ if marker_hash(&dst) != Some(dir_hash(&dst)) => write_marker(&dst)?,
                    _ => {}
                }
            } else if e["kind"] == "prompt" && st != "ok" {
                let ap = effective_prompt(s, tid, &prompts);
                apply_prompt(
                    &home().join(pr),
                    if act[tid] {
                        ap.map(|p| p.text.as_str())
                    } else {
                        None
                    },
                )?;
                changed += 1;
            }
            Ok(())
        })();
        if let Err(m) = res {
            skipped.push(format!(
                "{}: {} {}: {}",
                label,
                e["kind"].as_str().unwrap(),
                slug,
                m
            ));
        }
    }
    for (tid, label, _, _) in PROVIDERS {
        if pl
            .iter()
            .any(|e| e["target"] == tid && e["kind"] == "disable" && e["state"] != "ok")
        {
            match apply_disabled(tid, &desired_disabled(s, tid, &act), &applied_set(s, tid)) {
                Ok(_) => changed += 1,
                Err(m) => skipped.push(format!("{}: {}", label, m)),
            }
        }
    }
    let (n, sk) = items::sync(s, &pl, force, focus);
    changed += n;
    skipped.extend(sk);
    json!({"changed": changed, "skipped": skipped})
}

fn full_state(report: Value) -> Value {
    let s = load_state();
    let act = active_targets(&s);
    let det = detected();
    let pl = plan(&s);
    let mut diff_total = 0;
    let targets: Vec<Value> = PROVIDERS.iter().map(|(id, label, sk, pr)| {
        let mine: Vec<&Value> = pl.iter().filter(|e| e["target"] == *id).collect();
        let diffs: Vec<Value> = mine.iter().filter(|e| e["state"] != "ok").map(|e| (*e).clone()).collect();
        diff_total += diffs.len();
        let (skp, prp) = (home().join(sk), home().join(pr));
        json!({"id": id, "label": label, "active": act[*id], "detected": det[*id], "skillsDir": skp, "promptFile": prp,
            "installed": skp.is_dir() || prp.parent().map(|d| d.is_dir()).unwrap_or(false),
            "diffs": diffs, "okCount": mine.iter().filter(|e| e["state"] == "ok").count()})
    }).collect();
    let mut skills = list_skills(&s);
    for sk in skills.iter_mut() {
        let slug = sk["slug"].as_str().unwrap().to_string();
        let mut o = serde_json::Map::new();
        for (t, m) in &s.overrides {
            if let Some(b) = m.get(&slug) {
                o.insert(t.clone(), json!(b));
            }
        }
        sk["overrides"] = Value::Object(o);
        let sdir = skills_dir().join(&slug);
        if let Some(sj) =
            read(&sdir.join(SRC_FILE)).and_then(|x| serde_json::from_str::<Value>(&x).ok())
        {
            sk["source"] = json!({"repo": sj["repo"], "url": sj["url"], "ref": sj["ref"], "subpath": sj["subpath"], "commit": sj["commit"]});
            sk["modified"] = json!(dir_hash(&sdir) != sj["importedHash"].as_str().unwrap_or(""));
        }
    }
    let prompts: Vec<Value> = load_prompts().into_iter().map(|(k, v)| json!({"id": k, "name": v.name, "text": v.text, "active": s.active_prompt.as_deref() == Some(&k)})).collect();
    json!({"skills": skills, "prompts": prompts, "targets": targets, "diffCount": diff_total, "promptOverrides": s.prompt_overrides, "lastSync": s.local.last_sync, "items": items::view(&s, &act), "settings": {"theme": load_settings().theme, "lang": load_settings().lang, "headroom": load_settings().headroom}, "git": git_view(&load_settings()), "report": report, "dataDir": data_dir()})
}

fn effective_skills(s: &State, tid: &str, all: &[String]) -> Vec<String> {
    all.iter()
        .filter(|slug| {
            s.overrides
                .get(tid)
                .and_then(|m| m.get(*slug))
                .copied()
                .unwrap_or_else(|| s.enabled_skills.contains(slug))
        })
        .cloned()
        .collect()
}
fn effective_prompt<'a>(
    s: &State,
    tid: &str,
    prompts: &'a BTreeMap<String, Prompt>,
) -> Option<&'a Prompt> {
    match s.prompt_overrides.get(tid) {
        Some(id) if id.is_empty() => None,
        Some(id) => prompts.get(id),
        None => s.active_prompt.as_ref().and_then(|i| prompts.get(i)),
    }
}

// ---------- vista per provider (sola lettura + file consentiti) ----------
static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
fn remember(p: &Path) -> String {
    let s = p.to_string_lossy().to_string();
    SEEN.lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(s.clone());
    s
}
fn subdirs(d: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(d)
        .map(|r| {
            r.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_dir() && !p.file_name().unwrap().to_string_lossy().starts_with('.')
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}
fn scan_skills(dir: &Path, source: &str, kind: &str, skip: &[&str]) -> Vec<Value> {
    let mut v = vec![];
    for d in subdirs(dir) {
        let n = d.file_name().unwrap().to_string_lossy().to_string();
        if skip.contains(&n.as_str()) {
            continue;
        }
        let sk = d.join("SKILL.md");
        let Some(c) = read(&sk) else { continue };
        let fm = frontmatter(&c).unwrap_or_default();
        v.push(json!({"slug": n, "name": fm.get("name").cloned().unwrap_or(n.clone()), "description": fm.get("description").cloned().unwrap_or_default(),
            "source": source, "kind": kind, "path": remember(&sk)}));
    }
    v
}
fn jfile(p: &Path) -> Value {
    read(p)
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null)
}

fn provider_view(id: &str) -> Result<Value, String> {
    let (tid, label, sk, pr) = *PROVIDERS
        .iter()
        .find(|p| p.0 == id)
        .ok_or("Provider sconosciuto")?;
    SEEN.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let s = load_state();
    let pl = plan(&s);
    let udir = home().join(sk);
    let archive = list_skills(&s);
    let mut skills: Vec<Value> = vec![];
    for a in &archive {
        let slug = a["slug"].as_str().unwrap();
        let global = a["enabled"].as_bool().unwrap_or(false);
        let ov = s.overrides.get(tid).and_then(|m| m.get(slug)).copied();
        let st = pl
            .iter()
            .find(|e| e["target"] == tid && e["kind"] == "skill" && e["slug"] == slug)
            .map(|e| e["state"].clone())
            .unwrap_or(Value::Null);
        skills.push(json!({"slug": slug, "name": a["name"], "description": a["description"], "source": "Archivio Unison", "kind": "hub",
            "effective": ov.unwrap_or(global), "global": global, "override": ov, "state": st, "path": remember(&skills_dir().join(slug).join("SKILL.md"))}));
    }
    let in_archive = |n: &str| archive.iter().any(|a| a["slug"] == n);
    for mut r in scan_skills(&udir, "Cartella utente del provider", "local", &["synced"]) {
        let slug = r["slug"].as_str().unwrap().to_string();
        if udir.join(&slug).join(MARKER).exists() {
            if in_archive(&slug) {
                continue;
            }
            r["kind"] = json!("orphan");
        }
        skills.push(r);
    }
    match tid {
        "claudeAgent" => {
            for b in subdirs(&udir.join("synced")) {
                skills.extend(scan_skills(
                    &b,
                    "Sincronizzate da claude.ai",
                    "external",
                    &[],
                ));
            }
            for b in subdirs(&home().join(".claude/plugins/synced")) {
                for p in subdirs(&b) {
                    let pn = p.file_name().unwrap().to_string_lossy().to_string();
                    skills.extend(scan_skills(
                        &p.join("skills"),
                        &format!("Plugin: {}", pn),
                        "external",
                        &[],
                    ));
                }
            }
        }
        "antigravity" => skills.extend(scan_skills(
            &home().join(".gemini/antigravity-cli/builtin/skills"),
            "Integrate in Antigravity",
            "external",
            &[],
        )),
        "opencode" => {
            skills.extend(scan_skills(
                &home().join(".config/opencode/skills"),
                "Cartella di OpenCode (~/.config/opencode/skills)",
                "external",
                &[],
            ));
            skills.extend(scan_skills(
                &home().join(".claude/skills"),
                "Condivise con Claude Code (~/.claude/skills)",
                "external",
                &["synced"],
            ));
        }
        _ => skills.extend(scan_skills(
            &home().join(".codex/skills"),
            "Cartella storica di Codex (~/.codex/skills)",
            "external",
            &[],
        )),
    }
    // righe che l'utente può spegnere su questo provider
    let off = present_disabled(tid);
    for r in skills.iter_mut() {
        let kind = r["kind"].as_str().unwrap_or("");
        let can = match tid {
            "claudeAgent" => kind == "local",
            "opencode" | "codex" => kind == "local" || kind == "external",
            _ => false,
        };
        if can {
            r["canDisable"] = json!(true);
            r["off"] = json!(off.contains(r["slug"].as_str().unwrap()));
        }
    }
    if tid == "antigravity" {
        let cfg = jfile(&agy_cfg());
        let mut dirs = subdirs(&home().join(".gemini/antigravity-cli/builtin/plugins"));
        dirs.extend(subdirs(&home().join(".gemini/config/plugins")));
        for d in dirs {
            let id = d.file_name().unwrap().to_string_lossy().to_string();
            let meta = jfile(&d.join("plugin.json"));
            let enabled = cfg["plugins"][&id]["enabled"]
                .as_bool()
                .unwrap_or(!meta["disabled"].as_bool().unwrap_or(false));
            skills.push(json!({"slug": id, "name": meta["name"], "description": meta["description"], "source": "Plugin Antigravity", "kind": "plugin",
                "canDisable": true, "off": !enabled, "path": remember(&d.join("plugin.json"))}));
        }
    }
    let mut instructions = vec![];
    let pf = home().join(pr);
    if let Some(c) = read(&pf) {
        instructions.push(json!({"label": pf.file_name().unwrap().to_string_lossy(), "source": "Globale", "path": remember(&pf), "hasBlock": block_re().is_match(&c), "size": c.len()}));
    }
    let mcp = items::provider_mcp(&s, tid);
    let docs = items::provider_docs(&s, tid);
    let prompts = load_prompts();
    let gname = s
        .active_prompt
        .as_ref()
        .and_then(|i| prompts.get(i))
        .map(|p| p.name.clone());
    Ok(
        json!({"id": tid, "label": label, "skills": skills, "instructions": instructions, "mcp": mcp, "docs": docs,
        "promptOverride": s.prompt_overrides.get(tid), "globalPrompt": gname}),
    )
}

// ---------- spegnere skill/plugin per provider (scrive nelle config del provider) ----------
const TOML_BEGIN: &str = "# UNISON:BEGIN (gestito da Unison: non modificare a mano)";
const TOML_END: &str = "# UNISON:END";
fn claude_settings() -> PathBuf {
    home().join(".claude/settings.json")
}
fn opencode_cfg() -> PathBuf {
    home().join(".config/opencode/opencode.json")
}
fn codex_cfg() -> PathBuf {
    home().join(".codex/config.toml")
}
fn agy_cfg() -> PathBuf {
    home().join(".gemini/config/config.json")
}

fn desired_disabled(s: &State, tid: &str, act: &BTreeMap<String, bool>) -> BTreeSet<String> {
    if act.get(tid).copied().unwrap_or(false) {
        s.disabled
            .get(tid)
            .map(|v| v.iter().cloned().collect())
            .unwrap_or_default()
    } else {
        BTreeSet::new()
    }
}
fn applied_set(s: &State, tid: &str) -> BTreeSet<String> {
    s.local
        .applied
        .get(tid)
        .map(|v| v.iter().cloned().collect())
        .unwrap_or_default()
}
fn agy_explicit_true(id: &str) -> bool {
    jfile(&agy_cfg())["plugins"][id]["enabled"].as_bool() == Some(true)
}

fn toml_block(text: &str) -> Option<(usize, usize)> {
    let a = text.find(TOML_BEGIN)?;
    let b = text[a..].find(TOML_END)? + a + TOML_END.len();
    Some((a, b))
}
fn toml_names(text: &str) -> BTreeSet<String> {
    let mut v = BTreeSet::new();
    if let Some((a, b)) = toml_block(text) {
        for l in text[a..b].lines() {
            if let Some(r) = l.trim().strip_prefix("name = ") {
                if let Ok(n) = serde_json::from_str::<String>(r.trim()) {
                    v.insert(n);
                }
            }
        }
    }
    v
}
/// id attualmente spenti nelle config del provider (skill per Claude/OpenCode/Codex, plugin per Antigravity)
fn present_disabled(tid: &str) -> BTreeSet<String> {
    match tid {
        "claudeAgent" => jfile(&claude_settings())["skillOverrides"]
            .as_object()
            .map(|o| {
                o.iter()
                    .filter(|(_, v)| v.as_str() == Some("off"))
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default(),
        "opencode" => jfile(&opencode_cfg())["permissions"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter(|r| r["action"] == "skill" && r["effect"] == "deny")
                    .filter_map(|r| r["resource"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default(),
        "codex" => read(&codex_cfg())
            .map(|t| toml_names(&t))
            .unwrap_or_default(),
        "antigravity" => jfile(&agy_cfg())["plugins"]
            .as_object()
            .map(|o| {
                o.iter()
                    .filter(|(_, v)| v["enabled"].as_bool() == Some(false))
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default(),
        _ => BTreeSet::new(),
    }
}
fn load_json_obj(p: &Path) -> Result<Value, String> {
    match read_opt(p)? {
        Some(t) if !t.trim().is_empty() => match serde_json::from_str::<Value>(&t) {
            Ok(v) if v.is_object() => Ok(v),
            _ => Err(format!(
                "{} non è un JSON valido (forse contiene commenti): modificalo a mano",
                p.display()
            )),
        },
        _ => Ok(json!({})),
    }
}
fn save_json(p: &Path, v: &Value) -> Result<(), String> {
    backup_file(p)?;
    write(p, format!("{}\n", serde_json::to_string_pretty(v).unwrap()))
}
fn apply_disabled(
    tid: &str,
    desired: &BTreeSet<String>,
    applied: &BTreeSet<String>,
) -> Result<(), String> {
    let release: BTreeSet<String> = applied.difference(desired).cloned().collect();
    match tid {
        "claudeAgent" => {
            let p = claude_settings();
            let mut v = load_json_obj(&p)?;
            let o = v.as_object_mut().unwrap();
            let so = o.entry("skillOverrides").or_insert(json!({}));
            if !so.is_object() {
                *so = json!({});
            }
            let m = so.as_object_mut().unwrap();
            for d in desired {
                m.insert(d.clone(), json!("off"));
            }
            for r in &release {
                if m.get(r).and_then(|x| x.as_str()) == Some("off") {
                    m.remove(r);
                }
            }
            if m.is_empty() {
                o.remove("skillOverrides");
            }
            save_json(&p, &v)
        }
        "opencode" => {
            let p = opencode_cfg();
            if home().join(".config/opencode/opencode.jsonc").exists() {
                return Err(
                    "esiste opencode.jsonc (con commenti): modifica le regole a mano".into(),
                );
            }
            let mut v = load_json_obj(&p)?;
            let o = v.as_object_mut().unwrap();
            let arr = o.entry("permissions").or_insert(json!([]));
            if !arr.is_array() {
                return Err(
                    "la chiave 'permissions' di opencode.json ha un formato inatteso".into(),
                );
            }
            let a = arr.as_array_mut().unwrap();
            a.retain(|r| {
                !(r["action"] == "skill"
                    && r["effect"] == "deny"
                    && r["resource"]
                        .as_str()
                        .map(|x| release.contains(x))
                        .unwrap_or(false))
            });
            for d in desired {
                if !a.iter().any(|r| {
                    r["action"] == "skill" && r["effect"] == "deny" && r["resource"] == d.as_str()
                }) {
                    a.push(json!({"action": "skill", "resource": d, "effect": "deny"}));
                }
            }
            if a.is_empty() {
                o.remove("permissions");
            }
            save_json(&p, &v)
        }
        "codex" => {
            let p = codex_cfg();
            let cur = read_opt(&p)?.unwrap_or_default();
            let mut base = match toml_block(&cur) {
                Some((a, b)) => format!("{}{}", &cur[..a], cur[b..].trim_start_matches('\n')),
                None => cur.clone(),
            };
            base = base.trim_end().to_string();
            if !desired.is_empty() {
                let mut blk = format!("{}\n", TOML_BEGIN);
                for d in desired {
                    blk.push_str(&format!(
                        "[[skills.config]]\nname = {}\nenabled = false\n\n",
                        serde_json::to_string(d).unwrap()
                    ));
                }
                blk.push_str(TOML_END);
                base = if base.is_empty() {
                    blk
                } else {
                    format!("{}\n\n{}", base, blk)
                };
            }
            if base.is_empty() {
                if p.exists() {
                    backup_file(&p)?;
                    fs::remove_file(&p).map_err(|e| e.to_string())?;
                }
                return Ok(());
            }
            let new = format!("{}\n", base);
            if new != cur {
                backup_file(&p)?;
                write(&p, new)?;
            }
            Ok(())
        }
        "antigravity" => {
            let p = agy_cfg();
            let mut v = load_json_obj(&p)?;
            let o = v.as_object_mut().unwrap();
            let pl = o.entry("plugins").or_insert(json!({}));
            if !pl.is_object() {
                return Err("la chiave 'plugins' di config.json ha un formato inatteso".into());
            }
            let m = pl.as_object_mut().unwrap();
            for (ids, val) in [(desired, false), (&release, true)] {
                for id in ids {
                    let e = m.entry(id.clone()).or_insert(json!({}));
                    if !e.is_object() {
                        *e = json!({});
                    }
                    e["enabled"] = json!(val);
                }
            }
            save_json(&p, &v)
        }
        _ => Ok(()),
    }
}

// ---------- GitHub ----------
fn tmp_dir() -> PathBuf {
    data_dir().join("tmp")
}
fn skill_dir(slug: &str) -> Result<PathBuf, String> {
    if !valid_slug(slug) {
        return Err("Nome non valido".into());
    }
    let d = skills_dir().join(slug);
    if !d.join("SKILL.md").is_file() {
        return Err("Skill inesistente".into());
    }
    Ok(d)
}
fn rel_ok(rel: &str) -> Result<PathBuf, String> {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') || rel.len() > 200 {
        return Err("Percorso non valido".into());
    }
    for c in rel.split('/') {
        if c.is_empty() || c == "." || c == ".." || c.starts_with('.') {
            return Err("Percorso non valido".into());
        }
    }
    Ok(PathBuf::from(rel))
}
fn is_text(p: &Path) -> bool {
    match fs::read(p) {
        Ok(b) => b.len() <= 1_000_000 && !b.contains(&0) && std::str::from_utf8(&b).is_ok(),
        Err(_) => false,
    }
}
fn sanitize_slug(s: &str) -> String {
    let mut o: String = s
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    o = o.trim_matches(|c| c == '-' || c == '_').to_string();
    if o.is_empty() {
        o = "skill".into();
    }
    o.truncate(64);
    o
}
/// (url git, ramo, sottocartella) da un URL GitHub o da "proprietario/repo"
fn parse_gh(input: &str) -> Result<(String, Option<String>, String), String> {
    let name = Regex::new(r"^[A-Za-z0-9_.-]+$").unwrap();
    let s = input.trim().trim_end_matches('/');
    let s = s.strip_suffix(".git").unwrap_or(s);
    let path = if let Some(r) = s.strip_prefix("https://github.com/") {
        r.to_string()
    } else if let Some(r) = s.strip_prefix("git@github.com:") {
        r.to_string()
    } else if Regex::new(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")
        .unwrap()
        .is_match(s)
    {
        s.to_string()
    } else {
        return Err("Inserisci un URL GitHub (https://github.com/proprietario/repo) oppure proprietario/repo".into());
    };
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() < 2 || !name.is_match(parts[0]) || !name.is_match(parts[1]) {
        return Err("URL GitHub non valido".into());
    }
    let (mut gref, mut sub) = (None, String::new());
    if parts.len() > 2 {
        if parts.len() >= 4 && parts[2] == "tree" {
            if !Regex::new(r"^[A-Za-z0-9_][A-Za-z0-9_./-]*$")
                .unwrap()
                .is_match(parts[3])
            {
                return Err("Nome del ramo non valido".into());
            }
            gref = Some(parts[3].to_string());
            sub = parts[4..].join("/");
            if sub.split('/').any(|c| c == ".." || c == ".") {
                return Err("Percorso non valido".into());
            }
        } else {
            return Err("URL non riconosciuto: usa l'indirizzo del repository o di una sua cartella (…/tree/ramo/percorso)".into());
        }
    }
    Ok((
        format!("https://github.com/{}/{}.git", parts[0], parts[1]),
        gref,
        sub,
    ))
}
fn run_git(args: &[&str], cwd: Option<&Path>, timeout_s: u64) -> Result<String, String> {
    let mut c = Command::new("git");
    c.args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
        .env(
            "PATH",
            format!(
                "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:{}",
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    let mut ch = c
        .spawn()
        .map_err(|e| format!("Impossibile avviare git ({}). È installato?", e))?;
    let start = Instant::now();
    loop {
        match ch.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if start.elapsed().as_secs() > timeout_s {
                    let _ = ch.kill();
                    let _ = ch.wait();
                    return Err("git: tempo scaduto".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    let out = ch.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let lines: Vec<&str> = err
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty() && !l.starts_with("hint:"))
            .collect();
        let msg: String = if lines.is_empty() {
            "errore sconosciuto".into()
        } else {
            lines.join(" | ")
        };
        return Err(format!(
            "git: {}",
            msg.chars().take(500).collect::<String>()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}
fn git_clone(url: &str, gref: Option<&str>, dest: &Path) -> Result<String, String> {
    let d = dest.to_string_lossy().to_string();
    let mut args = vec!["clone", "--depth", "1", "--no-tags", "--quiet"];
    if let Some(r) = gref {
        args.push("--branch");
        args.push(r);
    }
    args.push("--");
    args.push(url);
    args.push(&d);
    run_git(&args, None, 120)?;
    run_git(&["rev-parse", "HEAD"], Some(dest), 20)
}
fn find_skill_dirs(base: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if base.join("SKILL.md").is_file() {
        out.push(base.to_path_buf());
        return;
    }
    if depth == 0 {
        return;
    }
    let Ok(rd) = fs::read_dir(base) else { return };
    let mut es: Vec<_> = rd.flatten().collect();
    es.sort_by_key(|e| e.file_name());
    for e in es {
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_symlink() || !ft.is_dir() || e.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        find_skill_dirs(&e.path(), depth - 1, out);
    }
}
fn file_list(dir: &Path) -> Vec<Value> {
    let mut files = vec![];
    collect(dir, dir, &mut files);
    files.sort();
    files.iter().map(|(rel, p)| {
        let md = fs::metadata(p).ok();
        json!({"path": rel, "size": md.as_ref().map(|m| m.len()).unwrap_or(0), "exec": md.map(|m| m.permissions().mode() & 0o111 != 0).unwrap_or(false)})
    }).collect()
}
fn repo_label(url: &str) -> String {
    let u = url.trim_end_matches('/').trim_end_matches(".git");
    let v: Vec<&str> = u.rsplit('/').take(2).collect();
    if v.len() == 2 {
        format!("{}/{}", v[1], v[0])
    } else {
        u.to_string()
    }
}
fn write_meta(id: &str, v: &Value) -> Result<(), String> {
    write(&tmp_dir().join(id).join("meta.json"), v.to_string())
}
fn read_meta(id: &str) -> Result<Value, String> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err("Sessione di importazione non valida".into());
    }
    read(&tmp_dir().join(id).join("meta.json"))
        .and_then(|t| serde_json::from_str(&t).ok())
        .ok_or("Sessione di importazione scaduta: ripeti la ricerca".into())
}

fn gh_scan(body: &Value) -> Result<Value, String> {
    let (url, gref, sub) = parse_gh(s(body, "url"))?;
    gh_scan_url(&url, gref.as_deref(), &sub)
}
fn gh_scan_url(url: &str, gref: Option<&str>, sub: &str) -> Result<Value, String> {
    let _ = fs::remove_dir_all(tmp_dir());
    let id = new_id();
    let root = tmp_dir().join(&id).join("repo");
    fs::create_dir_all(root.parent().unwrap()).map_err(|e| e.to_string())?;
    let commit = git_clone(url, gref, &root)?;
    let base = if sub.is_empty() {
        root.clone()
    } else {
        root.join(sub)
    };
    if !base.is_dir() {
        return Err("Il percorso indicato non esiste nel repository".into());
    }
    let mut dirs = vec![];
    find_skill_dirs(&base, 6, &mut dirs);
    if dirs.is_empty() {
        return Err("Nessuna skill (cartella con un SKILL.md) trovata in questo repository".into());
    }
    write_meta(&id, &json!({"url": url, "ref": gref, "commit": commit}))?;
    let label = repo_label(url);
    let items: Vec<Value> = dirs.iter().map(|d| {
        let rel = d.strip_prefix(&root).unwrap().to_string_lossy().to_string();
        let name = if rel.is_empty() { label.rsplit('/').next().unwrap_or("skill").to_string() } else { d.file_name().unwrap().to_string_lossy().to_string() };
        let slug = sanitize_slug(&name);
        let md = read(&d.join("SKILL.md")).unwrap_or_default();
        let fm = frontmatter(&md);
        let files = file_list(d);
        let total: u64 = files.iter().map(|f| f["size"].as_u64().unwrap_or(0)).sum();
        let scripts = files.iter().any(|f| f["exec"] == true || matches!(Path::new(f["path"].as_str().unwrap()).extension().and_then(|e| e.to_str()), Some("sh" | "bash" | "zsh" | "py" | "js" | "mjs" | "ts" | "rb" | "pl" | "php" | "ps1" | "command")));
        let problem = if fm.as_ref().and_then(|m| m.get("description")).map(|x| x.is_empty()).unwrap_or(true) { Some("manca 'description' nel frontmatter") }
            else if total > 5_000_000 || files.len() > 200 { Some("troppo grande (max 5 MB / 200 file)") } else { None };
        json!({"rel": rel, "slug": slug, "description": fm.and_then(|m| m.get("description").cloned()).unwrap_or_default(),
            "files": files, "hasScripts": scripts, "problem": problem, "exists": skills_dir().join(&slug).exists()})
    }).collect();
    Ok(json!({"cloneId": id, "repo": label, "commit": commit, "skills": items}))
}
fn within_clone(id: &str, rel: &str) -> Result<PathBuf, String> {
    let root = tmp_dir().join(id).join("repo");
    if rel.is_empty() {
        return Ok(root);
    }
    for c in rel.split('/') {
        if c.is_empty() || c == "." || c == ".." {
            return Err("Percorso non valido".into());
        }
    }
    Ok(root.join(rel))
}
fn write_source(dst: &Path, meta: &Value, rel: &str, up_hash: &str) -> Result<(), String> {
    let ih = dir_hash(dst);
    let url = meta["url"].as_str().unwrap_or("");
    write(&dst.join(SRC_FILE), serde_json::to_string_pretty(&json!({"repo": repo_label(url), "url": url, "ref": meta["ref"], "subpath": rel,
        "commit": meta["commit"], "importedAt": now(), "importedHash": ih, "upstreamHash": up_hash})).unwrap())
}
fn gh_import(body: &Value) -> Result<(), String> {
    let id = s(body, "cloneId");
    let meta = read_meta(id)?;
    let items = body["items"]
        .as_array()
        .ok_or("Nessuna skill selezionata")?;
    if items.is_empty() {
        return Err("Nessuna skill selezionata".into());
    }
    let mut prepared = vec![];
    for it in items {
        let (rel, slug) = (
            it["rel"].as_str().unwrap_or(""),
            it["slug"].as_str().unwrap_or(""),
        );
        if !valid_slug(slug) {
            return Err(format!(
                "Nome non valido: «{}» (minuscole, numeri, - e _)",
                slug
            ));
        }
        if skills_dir().join(slug).exists() {
            return Err(format!(
                "In archivio esiste già una skill chiamata «{}»: cambia nome",
                slug
            ));
        }
        if prepared
            .iter()
            .any(|(_, sl, _): &(PathBuf, String, String)| sl == slug)
        {
            return Err(format!("Il nome «{}» è usato due volte", slug));
        }
        let src = within_clone(id, rel)?;
        let md = read(&src.join("SKILL.md")).ok_or("SKILL.md non trovato")?;
        norm_skill(slug, &md)?;
        prepared.push((src, slug.to_string(), rel.to_string()));
    }
    for (src, slug, rel) in prepared {
        let dst = skills_dir().join(&slug);
        let up = dir_hash(&src);
        copy_dir(&src, &dst)?;
        write(
            &dst.join("SKILL.md"),
            norm_skill(&slug, &read(&dst.join("SKILL.md")).unwrap_or_default())?,
        )?;
        write_source(&dst, &meta, &rel, &up)?;
    }
    let _ = fs::remove_dir_all(tmp_dir().join(id));
    Ok(())
}
fn diff_files(a: &Path, b: &Path) -> Vec<String> {
    let load = |d: &Path| -> BTreeMap<String, Vec<u8>> {
        let mut f = vec![];
        collect(d, d, &mut f);
        f.into_iter()
            .map(|(r, p)| (r, fs::read(p).unwrap_or_default()))
            .collect()
    };
    let (ma, mb) = (load(a), load(b));
    let mut out: Vec<String> = ma
        .keys()
        .chain(mb.keys())
        .filter(|k| ma.get(*k) != mb.get(*k))
        .cloned()
        .collect();
    out.sort();
    out.dedup();
    out
}
/// Controlla se l'origine GitHub di una skill è cambiata (clona in una cartella temporanea)
fn gh_check(body: &Value) -> Result<Value, String> {
    let slug = s(body, "slug");
    let dir = skill_dir(slug)?;
    let sj: Value = read(&dir.join(SRC_FILE))
        .and_then(|x| serde_json::from_str(&x).ok())
        .ok_or("Questa skill non viene da GitHub")?;
    let (url, gref, rel) = (
        sj["url"].as_str().unwrap_or("").to_string(),
        sj["ref"].as_str().map(String::from),
        sj["subpath"].as_str().unwrap_or("").to_string(),
    );
    let _ = fs::remove_dir_all(tmp_dir());
    let id = new_id();
    let root = tmp_dir().join(&id).join("repo");
    fs::create_dir_all(root.parent().unwrap()).map_err(|e| e.to_string())?;
    let commit = git_clone(&url, gref.as_deref(), &root)?;
    let src = within_clone(&id, &rel)?;
    if !src.join("SKILL.md").is_file() {
        let _ = fs::remove_dir_all(tmp_dir().join(&id));
        return Ok(json!({"state": "missing", "commit": commit}));
    }
    let up = dir_hash(&src);
    let cand = tmp_dir().join(&id).join("cand");
    copy_dir(&src, &cand)?;
    write(
        &cand.join("SKILL.md"),
        norm_skill(slug, &read(&cand.join("SKILL.md")).unwrap_or_default())?,
    )?;
    let modified = dir_hash(&dir) != sj["importedHash"].as_str().unwrap_or("");
    let state = if up == sj["upstreamHash"].as_str().unwrap_or("") {
        "same"
    } else if !modified {
        "update"
    } else {
        "conflict"
    };
    let files = diff_files(&dir, &cand);
    let res = json!({"cloneId": id, "state": state, "commit": commit, "modified": modified, "files": files,
        "mine": read(&dir.join("SKILL.md")), "theirs": read(&cand.join("SKILL.md"))});
    if state == "same" {
        let _ = fs::remove_dir_all(tmp_dir().join(&id));
    } else {
        write_meta(
            &id,
            &json!({"url": url, "ref": gref, "commit": commit, "slug": slug, "rel": rel, "upHash": up}),
        )?;
    }
    Ok(res)
}
fn gh_update(body: &Value) -> Result<(), String> {
    let (slug, id) = (s(body, "slug"), s(body, "cloneId"));
    let dir = skill_dir(slug)?;
    let meta = read_meta(id)?;
    if meta["slug"] != slug {
        return Err("La sessione di aggiornamento non corrisponde a questa skill".into());
    }
    let sj: Value = read(&dir.join(SRC_FILE))
        .and_then(|x| serde_json::from_str(&x).ok())
        .ok_or("Questa skill non viene da GitHub")?;
    let modified = dir_hash(&dir) != sj["importedHash"].as_str().unwrap_or("");
    if modified && !body["force"].as_bool().unwrap_or(false) {
        return Err("La skill ha modifiche locali: conferma la sovrascrittura".into());
    }
    let cand = tmp_dir().join(id).join("cand");
    if !cand.join("SKILL.md").is_file() {
        return Err("Sessione di aggiornamento scaduta: ripeti il controllo".into());
    }
    if modified {
        backup_skill(&dir, "skill", &dir)?;
    }
    fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
    copy_dir(&cand, &dir)?;
    write_source(
        &dir,
        &meta,
        meta["rel"].as_str().unwrap_or(""),
        meta["upHash"].as_str().unwrap_or(""),
    )?;
    let _ = fs::remove_dir_all(tmp_dir().join(id));
    Ok(())
}

// ---------- impostazioni e backup su Git ----------
#[derive(Serialize, Deserialize, Clone)]
#[serde(default, rename_all = "camelCase")]
struct Settings {
    theme: String,
    lang: String,
    git_url: String,
    git_branch: String,
    git_auto: bool,
    /// plugin esterno: mostra la sezione Headroom
    headroom: bool,
}
impl Default for Settings {
    fn default() -> Self {
        Settings {
            theme: "auto".into(),
            lang: "auto".into(),
            git_url: String::new(),
            git_branch: "main".into(),
            git_auto: false,
            headroom: false,
        }
    }
}
fn load_settings() -> Settings {
    read(&data_dir().join("settings.json"))
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}
fn save_settings(c: &Settings) -> Result<(), String> {
    write(
        &data_dir().join("settings.json"),
        serde_json::to_string_pretty(c).unwrap(),
    )
}

struct GitStatus {
    inflight: u32,
    last_push: u64,
    error: Option<String>,
    last_commit: Option<String>,
}
static GIT: Mutex<GitStatus> = Mutex::new(GitStatus {
    inflight: 0,
    last_push: 0,
    error: None,
    last_commit: None,
});
static PUSH_LOCK: Mutex<()> = Mutex::new(());
fn gst<R>(f: impl FnOnce(&mut GitStatus) -> R) -> R {
    f(&mut GIT.lock().unwrap_or_else(|e| e.into_inner()))
}
fn git_view(c: &Settings) -> Value {
    let (pushing, lp, err, lc) = gst(|g| {
        (
            g.inflight > 0,
            g.last_push,
            g.error.clone(),
            g.last_commit.clone(),
        )
    });
    json!({"connected": !c.git_url.is_empty() && data_dir().join(".git").exists(), "url": c.git_url, "branch": c.git_branch, "auto": c.git_auto,
        "pushing": pushing, "lastPush": lp, "error": err, "lastCommit": lc})
}
fn valid_remote(u: &str) -> Result<(), String> {
    let ok = Regex::new(r"^(https://[A-Za-z0-9.-]+(:[0-9]+)?/\S+|ssh://[A-Za-z0-9._@-]+(:[0-9]+)?/\S+|[A-Za-z0-9._-]+@[A-Za-z0-9.-]+:\S+)$").unwrap();
    if u.is_empty() || u.starts_with('-') || !ok.is_match(u) {
        return Err(
            "Indirizzo non valido: usa https://…, ssh://… oppure git@host:proprietario/repo.git"
                .into(),
        );
    }
    if Regex::new(r"^https://[^/]*@").unwrap().is_match(u) {
        return Err(
            "Non inserire credenziali nell'URL: usa una chiave SSH o il portachiavi di git".into(),
        );
    }
    Ok(())
}
fn valid_branch(b: &str) -> Result<(), String> {
    if !Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._/-]*$")
        .unwrap()
        .is_match(b)
        || b.contains("..")
        || b.ends_with('/')
        || b.ends_with(".lock")
    {
        return Err("Nome del ramo non valido".into());
    }
    Ok(())
}
fn git(args: &[&str]) -> Result<String, String> {
    run_git(args, Some(&data_dir()), 120)
}
fn friendly(e: String) -> String {
    let l = e.to_lowercase();
    if l.contains("rejected") || l.contains("non-fast-forward") || l.contains("fetch first") {
        "Il remoto contiene modifiche che qui non ci sono: scegli «Scarica» oppure «Sovrascrivi il remoto»".into()
    } else if l.contains("terminal prompts disabled")
        || l.contains("authentication")
        || l.contains("permission denied")
        || l.contains("could not read username")
    {
        format!("Autenticazione fallita. Configura le tue credenziali git (chiave SSH o portachiavi). Dettaglio: {}", e)
    } else if l.contains("host key verification") {
        "Host sconosciuto: collegati una volta da Terminale (es. ssh -T git@github.com) per fidarti dell'host, poi riprova".into()
    } else {
        e
    }
}
fn git_init(branch: &str) -> Result<(), String> {
    valid_branch(branch)?;
    fs::create_dir_all(data_dir()).map_err(|e| e.to_string())?;
    if !data_dir().join(".git").exists() {
        git(&["init", "-q"])?;
    }
    if git(&["rev-parse", "--verify", "-q", "HEAD"]).is_ok() {
        git(&["checkout", "-q", "-B", branch])?;
    } else {
        git(&["symbolic-ref", "HEAD", &format!("refs/heads/{}", branch)])?;
    }
    if git(&["config", "--get", "user.email"]).is_err() {
        git(&["config", "user.name", "Unison"])?;
        git(&["config", "user.email", "unison@localhost"])?;
    }
    Ok(())
}
/// Segreti e dati di questo Mac non devono mai finire nel repository: si verifica a ogni commit.
const GITIGNORE: &str = "backups/\ntmp/\nsettings.json\nlocal.json\nmcp-secrets.json\n*.tmp-unison\n.*.tmp-unison/\n.DS_Store\n";
fn commit_all(msg: &str) -> Result<bool, String> {
    let ignore = data_dir().join(".gitignore");
    if read(&ignore).as_deref() != Some(GITIGNORE) {
        write(&ignore, GITIGNORE)?;
    }
    git(&["add", "-A"])?;
    if git(&["status", "--porcelain"])?.trim().is_empty() {
        return Ok(false);
    }
    git(&["-c", "commit.gpgsign=false", "commit", "-q", "-m", msg])?;
    if let Ok(h) = git(&["rev-parse", "--short", "HEAD"]) {
        gst(|g| g.last_commit = Some(h));
    }
    Ok(true)
}
fn local_has_data() -> bool {
    fs::read_dir(skills_dir())
        .map(|r| {
            r.flatten()
                .any(|e| !e.file_name().to_string_lossy().starts_with('.'))
        })
        .unwrap_or(false)
        || read(&data_dir().join("prompts.json"))
            .map(|t| t.trim().len() > 2)
            .unwrap_or(false)
}
fn push_async() {
    gst(|g| g.inflight += 1);
    std::thread::spawn(|| {
        let _l = PUSH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let b = load_settings().git_branch;
        let r = git(&["push", "-q", "-u", "origin", &b]);
        gst(|g| {
            g.inflight = g.inflight.saturating_sub(1);
            match r {
                Ok(_) => {
                    g.last_push = now();
                    g.error = None;
                }
                Err(e) => g.error = Some(friendly(e)),
            }
        });
    });
}
fn commit_msg(path: &str, body: &Value) -> String {
    let id = body["slug"]
        .as_str()
        .or(body["name"].as_str())
        .or(body["id"].as_str())
        .unwrap_or("");
    let verb = match path {
        "/api/skill" => "Save skill",
        "/api/skill/toggle" => {
            if body["enabled"].as_bool().unwrap_or(false) {
                "Enable skill"
            } else {
                "Disable skill"
            }
        }
        "/api/skill/delete" => "Delete skill",
        "/api/skill/file/save" => "Save skill file",
        "/api/skill/file/delete" => "Delete skill file",
        "/api/prompt" => "Save prompt",
        "/api/prompt/activate" => "Change active prompt",
        "/api/prompt/delete" => "Delete prompt",
        "/api/override" => "Per-provider skill override",
        "/api/prompt/override" => "Per-provider prompt override",
        "/api/disable" => "Switch off/on on provider",
        "/api/target" => "Provider included/excluded",
        "/api/import" | "/api/gh/import" => "Import skill",
        "/api/gh/update" => "Update skill from GitHub",
        "/api/sync" => "Sync",
        "/api/backups/restore" => "Restore backup",
        "/api/adopt" => "Adopt provider version",
        "/api/item/save" => "Save item",
        "/api/item/toggle" => "Enable/disable item",
        "/api/item/override" => "Per-provider item override",
        "/api/item/delete" => "Delete item",
        "/api/item/import" => "Import item",
        _ => "Update Unison",
    };
    if id.is_empty() {
        verb.to_string()
    } else {
        format!("{}: {}", verb, id)
    }
}
fn git_autosave(msg: &str) {
    let c = load_settings();
    if !c.git_auto || c.git_url.is_empty() || !data_dir().join(".git").exists() {
        return;
    }
    match commit_all(msg) {
        Ok(true) => push_async(),
        Ok(false) => {}
        Err(e) => gst(|g| g.error = Some(e)),
    }
}
fn git_connect(url: &str, branch: &str, mode: &str) -> Result<Value, String> {
    git_init(branch)?;
    if git(&["remote", "get-url", "origin"]).is_ok() {
        git(&["remote", "set-url", "origin", url])?;
    } else {
        git(&["remote", "add", "origin", url])?;
    }
    let remote_has = !git(&["ls-remote", "--heads", "origin", branch])
        .map_err(friendly)?
        .trim()
        .is_empty();
    let finish = |auto_push: bool| -> Result<Value, String> {
        let mut c = load_settings();
        c.git_url = url.into();
        c.git_branch = branch.into();
        c.git_auto = true;
        save_settings(&c)?;
        gst(|g| g.error = None);
        if auto_push {
            gst(|g| g.last_push = now());
        }
        Ok(json!({"needsChoice": false}))
    };
    if remote_has {
        match mode {
            "pull" => {
                backup_archive("pre-git")?;
                commit_all("Local save before pulling from remote")?;
                git(&["fetch", "-q", "origin", branch]).map_err(friendly)?;
                git(&["reset", "-q", "--hard", "FETCH_HEAD"])?;
                git(&[
                    "branch",
                    "-q",
                    &format!("--set-upstream-to=origin/{}", branch),
                ])
                .ok();
                return finish(false);
            }
            "push" => {
                commit_all("Unison save")?;
                git(&["fetch", "-q", "origin", branch]).map_err(friendly)?;
                git(&["push", "-q", "--force-with-lease", "-u", "origin", branch])
                    .map_err(friendly)?;
                return finish(true);
            }
            _ => {
                if local_has_data() {
                    return Ok(
                        json!({"needsChoice": true, "remoteHasData": true, "localHasData": true}),
                    );
                }
                git(&["fetch", "-q", "origin", branch]).map_err(friendly)?;
                git(&["reset", "-q", "--hard", "FETCH_HEAD"])?;
                return finish(false);
            }
        }
    }
    commit_all("Unison first save")?;
    if git(&["rev-parse", "--verify", "-q", "HEAD"]).is_err() {
        commit_empty_marker()?;
    }
    git(&["push", "-q", "-u", "origin", branch]).map_err(friendly)?;
    finish(true)
}
fn commit_empty_marker() -> Result<(), String> {
    git(&[
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "Initialize Unison",
    ])?;
    Ok(())
}
fn git_cfg() -> Result<Settings, String> {
    let c = load_settings();
    if c.git_url.is_empty() || !data_dir().join(".git").exists() {
        return Err("Nessun repository collegato".into());
    }
    Ok(c)
}
fn git_sync_now() -> Result<(), String> {
    let c = git_cfg()?;
    commit_all("Manual sync")?;
    if git(&["fetch", "-q", "origin", &c.git_branch]).is_ok()
        && git(&["merge", "-q", "--ff-only", "FETCH_HEAD"]).is_err()
    {
        gst(|g| g.error = Some(friendly("rejected non-fast-forward".into())));
        return Err(friendly("rejected non-fast-forward".into()));
    }
    let r = git(&["push", "-q", "-u", "origin", &c.git_branch]).map_err(friendly);
    gst(|g| match &r {
        Ok(_) => {
            g.last_push = now();
            g.error = None;
        }
        Err(e) => g.error = Some(e.clone()),
    });
    r.map(|_| ())
}
fn git_pull() -> Result<(), String> {
    let c = git_cfg()?;
    commit_all("Save before pulling")?;
    git(&["fetch", "-q", "origin", &c.git_branch]).map_err(friendly)?;
    git(&["merge", "-q", "--ff-only", "FETCH_HEAD"]).map_err(|_| "Le modifiche locali e quelle del remoto sono diverse: scegli «Sostituisci con il remoto» oppure «Sovrascrivi il remoto»".to_string())?;
    gst(|g| g.error = None);
    Ok(())
}
fn git_replace_local() -> Result<(), String> {
    let c = git_cfg()?;
    backup_archive("pre-git")?;
    commit_all("Local save before replacing with remote")?;
    git(&["fetch", "-q", "origin", &c.git_branch]).map_err(friendly)?;
    git(&["reset", "-q", "--hard", "FETCH_HEAD"])?;
    gst(|g| g.error = None);
    Ok(())
}
fn git_force_push() -> Result<(), String> {
    let c = git_cfg()?;
    commit_all("Unison save")?;
    let _ = git(&["fetch", "-q", "origin", &c.git_branch]);
    git(&[
        "push",
        "-q",
        "--force-with-lease",
        "-u",
        "origin",
        &c.git_branch,
    ])
    .map_err(friendly)?;
    gst(|g| {
        g.last_push = now();
        g.error = None;
    });
    Ok(())
}
fn dir_size(p: &Path) -> u64 {
    fs::read_dir(p)
        .map(|r| {
            r.flatten()
                .map(|e| match e.file_type() {
                    Ok(t) if t.is_dir() => dir_size(&e.path()),
                    Ok(_) => e.metadata().map(|m| m.len()).unwrap_or(0),
                    Err(_) => 0,
                })
                .sum()
        })
        .unwrap_or(0)
}
fn settings_info() -> Result<Value, String> {
    Ok(
        json!({"backupsCount": backup::count(), "backupsBytes": dir_size(&backups_dir()), "version": env!("CARGO_PKG_VERSION"), "dataDir": data_dir()}),
    )
}
fn open_folder(body: &Value) -> Result<Value, String> {
    let url = match s(body, "what") {
        "headroom" => Some(headroom::REPO.to_string()),
        "headroom-dashboard" => Some(format!("{}/dashboard", headroom::URL)),
        _ => None,
    };
    if let Some(url) = url {
        Command::new("open")
            .arg(url)
            .spawn()
            .map_err(|e| e.to_string())?;
        return Ok(json!({}));
    }
    let p = match s(body, "what") {
        "data" => data_dir(),
        "backups" => backups_dir(),
        _ => return Err("Cartella sconosciuta".into()),
    };
    fs::create_dir_all(&p).map_err(|e| e.to_string())?;
    Command::new("open")
        .arg(&p)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(json!({}))
}

fn norm_skill(slug: &str, content: &str) -> Result<String, String> {
    let fm = frontmatter(content)
        .ok_or("La skill deve iniziare con un blocco frontmatter (--- name / description ---)")?;
    if fm.get("description").map(|d| d.is_empty()).unwrap_or(true) {
        return Err("Manca 'description' nel frontmatter: serve ai provider per decidere quando usare la skill".into());
    }
    let line = format!("name: {}", slug);
    if fm.contains_key("name") {
        Ok(Regex::new(r"(?m)^name:.*$")
            .unwrap()
            .replace(content, regex::NoExpand(&line))
            .to_string())
    } else {
        Ok(Regex::new(r"^---[ \t]*\r?\n")
            .unwrap()
            .replace(content, regex::NoExpand(&format!("---\n{}\n", line)))
            .to_string())
    }
}

/// Porta in archivio la versione di una skill presente in un provider.
fn adopt_skill(tid: &str, slug: &str) -> Result<(), String> {
    let sk = PROVIDERS
        .iter()
        .find(|p| p.0 == tid)
        .ok_or("Provider sconosciuto")?
        .2;
    let archive = skill_dir(slug)?;
    let src = home().join(sk).join(slug);
    let md = read_opt(&src.join("SKILL.md"))?.ok_or("Skill non trovata")?;
    let md = norm_skill(slug, &md)?;
    backup_skill(&archive, "skill", &archive)?;
    let source = read_opt(&archive.join(SRC_FILE))?;
    let tmp = staging(&archive)?;
    copy_dir(&src, &tmp)?;
    write(&tmp.join("SKILL.md"), md)?;
    if let Some(s) = source {
        write(&tmp.join(SRC_FILE), s)?;
    }
    swap_in(&tmp, &archive)
}

/// Differenze di un elemento: `before` = com'è nel provider, `after` = come sarà dopo il Sync.
fn diff(st: &State, body: &Value) -> Result<Value, String> {
    let (tid, kind, slug) = (s(body, "target"), s(body, "kind"), s(body, "slug"));
    let (_, _, sk, pr) = *PROVIDERS
        .iter()
        .find(|p| p.0 == tid)
        .ok_or("Provider sconosciuto")?;
    let on = active_targets(st)[tid];
    match kind {
        "skill" => {
            if slug.is_empty() || slug.starts_with('.') || slug.contains('/') {
                return Err("Nome non valido".into());
            }
            let (a, b) = (home().join(sk).join(slug), skills_dir().join(slug));
            let wanted = on && effective_skills(st, tid, &[slug.to_string()]).len() == 1;
            let text = |p: PathBuf| match p.is_file() {
                false => Some(String::new()),
                true if is_text(&p) => read(&p),
                true => None,
            };
            let after = |f: &str| {
                if wanted {
                    text(b.join(f))
                } else {
                    Some(String::new())
                }
            };
            let empty = tmp_dir().join("-");
            Ok(diff_files(&a, if wanted { &b } else { &empty })
                .iter()
                .map(|f| json!({"path": f, "before": text(a.join(f)), "after": after(f)}))
                .collect())
        }
        "prompt" => {
            let path = home().join(pr);
            let before = read_opt(&path)?
                .and_then(|c| block_re().captures(&c).map(|x| x[1].trim().to_string()));
            let prompts = load_prompts();
            let after = effective_prompt(st, tid, &prompts)
                .filter(|_| on)
                .map(|p| p.text.trim());
            Ok(
                json!([{"path": pr, "before": before.unwrap_or_default(), "after": after.unwrap_or_default()}]),
            )
        }
        _ => items::diff(st, tid, kind, slug, on),
    }
}

fn import_candidates() -> Value {
    let mut res = vec![];
    let mut seen_dirs: Vec<&str> = vec![];
    for (tid, label, sk, _) in PROVIDERS {
        if seen_dirs.contains(&sk) {
            continue;
        }
        seen_dirs.push(sk);
        let Ok(rd) = fs::read_dir(home().join(sk)) else {
            continue;
        };
        let mut es: Vec<_> = rd.flatten().collect();
        es.sort_by_key(|e| e.file_name());
        for e in es {
            let slug = e.file_name().to_string_lossy().to_string();
            let p = e.path();
            if slug.starts_with('.')
                || p.is_symlink()
                || !p.join("SKILL.md").is_file()
                || p.join(MARKER).exists()
                || skills_dir().join(&slug).exists()
                || !valid_slug(&slug)
            {
                continue;
            }
            let fm =
                frontmatter(&read(&p.join("SKILL.md")).unwrap_or_default()).unwrap_or_default();
            res.push(json!({"target": tid, "label": label, "slug": slug, "description": fm.get("description").cloned().unwrap_or_default()}));
        }
    }
    Value::Array(res)
}

fn s<'a>(b: &'a Value, k: &str) -> &'a str {
    b[k].as_str().unwrap_or("")
}

pub fn api(path: &str, body: Value) -> Result<Value, String> {
    // operazioni lente (rete): fuori dal lock, così l'interfaccia resta reattiva
    match path {
        "/api/settings/info" => return settings_info(),
        "/api/backups/list" => return Ok(backup::list()),
        "/api/open" => return open_folder(&body),
        "/api/headroom/status" => return Ok(headroom::status()),
        "/api/headroom/start" => return headroom::start(),
        "/api/headroom/history" => return headroom::history(),
        "/api/gh/scan" => return gh_scan(&body),
        "/api/gh/check" => return gh_check(&body),
        _ => {}
    }
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    fs::create_dir_all(skills_dir()).map_err(|e| e.to_string())?;
    if path == "/api/store/reset" {
        reset_store(s(&body, "file"))?;
        check_stores()?;
        return Ok(full_state(Value::Null));
    }
    check_stores()?;
    let mut st = load_state();
    let mut do_sync = true;
    match path {
        "/api/backups/clean" => return Ok(backup::clean(body["days"].as_u64().unwrap_or(30))),
        "/api/backups/restore" => backup::restore(s(&body, "name"))?,
        "/api/diff" => return diff(&st, &body),
        "/api/adopt" if s(&body, "kind") == "skill" => {
            adopt_skill(s(&body, "target"), s(&body, "slug"))?
        }
        "/api/state" => return Ok(full_state(Value::Null)),
        "/api/import-candidates" => return Ok(import_candidates()),
        "/api/skill" => {
            let slug = s(&body, "slug").trim();
            if !valid_slug(slug) {
                return Err("Nome non valido: usa minuscole, numeri, - e _ (max 64)".into());
            }
            let d = skills_dir().join(slug);
            if body["isNew"].as_bool().unwrap_or(false) && d.exists() {
                return Err("Esiste già una skill con questo nome".into());
            }
            let content = norm_skill(slug, s(&body, "content"))?;
            write(&d.join("SKILL.md"), &content)?;
        }
        "/api/skill/toggle" => {
            let slug = s(&body, "slug").to_string();
            if !skills_dir().join(&slug).join("SKILL.md").is_file() {
                return Err("Skill inesistente".into());
            }
            st.enabled_skills.retain(|x| x != &slug);
            if body["enabled"].as_bool().unwrap_or(false) {
                st.enabled_skills.push(slug);
            }
            st.enabled_skills.sort();
            save_state(&st)?;
        }
        "/api/skill/delete" => {
            let slug = s(&body, "slug");
            let dir = skill_dir(slug)?;
            backup_skill(&dir, "skill", &dir)?;
            fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
            st.enabled_skills.retain(|x| x != slug);
            for m in st.overrides.values_mut() {
                m.remove(slug);
            }
            save_state(&st)?;
        }
        "/api/prompt" => {
            let name = s(&body, "name").trim();
            if name.is_empty() {
                return Err("Dai un nome al prompt".into());
            }
            let id = body["id"]
                .as_str()
                .filter(|x| !x.is_empty())
                .map(String::from)
                .unwrap_or_else(new_id);
            let mut p = load_prompts();
            p.insert(
                id.clone(),
                Prompt {
                    name: name.into(),
                    text: s(&body, "text").into(),
                },
            );
            save_prompts(&p)?;
            if body["activate"].as_bool().unwrap_or(false) {
                st.active_prompt = Some(id);
                save_state(&st)?;
            }
        }
        "/api/prompt/activate" => {
            let id = body["id"].as_str().map(String::from);
            if let Some(i) = &id {
                if !load_prompts().contains_key(i) {
                    return Err("Prompt inesistente".into());
                }
            }
            st.active_prompt = id;
            save_state(&st)?;
        }
        "/api/prompt/delete" => {
            let id = s(&body, "id").to_string();
            let mut p = load_prompts();
            p.remove(&id);
            save_prompts(&p)?;
            if st.active_prompt.as_deref() == Some(&id) {
                st.active_prompt = None;
            }
            st.prompt_overrides.retain(|_, v| v != &id);
            save_state(&st)?;
        }
        "/api/target" => {
            let id = s(&body, "id");
            if !PROVIDERS.iter().any(|p| p.0 == id) {
                return Err("Provider sconosciuto".into());
            }
            st.local
                .targets
                .insert(id.into(), body["active"].as_bool().unwrap_or(false));
            save_state(&st)?;
        }
        "/api/import" => {
            let (t, slug) = (s(&body, "target"), s(&body, "slug"));
            let sk = PROVIDERS
                .iter()
                .find(|p| p.0 == t)
                .ok_or("Provider sconosciuto")?
                .2;
            let src = home().join(sk).join(slug);
            if !valid_slug(slug) || !src.join("SKILL.md").is_file() {
                return Err("Skill non trovata".into());
            }
            let dst = skills_dir().join(slug);
            if dst.exists() {
                return Err("In archivio esiste già una skill con questo nome".into());
            }
            copy_dir(&src, &dst)?;
            do_sync = false;
        }
        "/api/override" => {
            let (t, slug) = (s(&body, "target"), s(&body, "slug"));
            if !PROVIDERS.iter().any(|p| p.0 == t) {
                return Err("Provider sconosciuto".into());
            }
            if !skills_dir().join(slug).join("SKILL.md").is_file() {
                return Err("Skill inesistente in archivio".into());
            }
            match body["enabled"].as_bool() {
                Some(b) => {
                    st.overrides
                        .entry(t.into())
                        .or_default()
                        .insert(slug.into(), b);
                }
                None => {
                    if let Some(m) = st.overrides.get_mut(t) {
                        m.remove(slug);
                    }
                }
            }
            save_state(&st)?;
        }
        "/api/prompt/override" => {
            let t = s(&body, "target");
            if !PROVIDERS.iter().any(|p| p.0 == t) {
                return Err("Provider sconosciuto".into());
            }
            match body["id"].as_str() {
                None => {
                    st.prompt_overrides.remove(t);
                }
                Some("") => {
                    st.prompt_overrides.insert(t.into(), String::new());
                }
                Some(id) => {
                    if !load_prompts().contains_key(id) {
                        return Err("Prompt inesistente".into());
                    }
                    st.prompt_overrides.insert(t.into(), id.into());
                }
            }
            save_state(&st)?;
        }
        "/api/local/delete" => {
            let (t, slug) = (s(&body, "target"), s(&body, "slug"));
            let sk = PROVIDERS
                .iter()
                .find(|p| p.0 == t)
                .ok_or("Provider sconosciuto")?
                .2;
            if slug.is_empty() || slug.starts_with('.') || slug.contains('/') || slug.contains('\\')
            {
                return Err("Nome non valido".into());
            }
            let d = home().join(sk).join(slug);
            if d.is_symlink() || !d.join("SKILL.md").is_file() {
                return Err("Skill non trovata".into());
            }
            if d.join(MARKER).exists() {
                return Err("Questa skill è gestita da Unison: disattivala dall'archivio".into());
            }
            backup_skill(&d, t, &d)?;
            fs::remove_dir_all(&d).map_err(|e| e.to_string())?;
        }
        "/api/disable" => {
            let (tid, id) = (s(&body, "target"), s(&body, "id").to_string());
            if !PROVIDERS.iter().any(|p| p.0 == tid) {
                return Err("Provider sconosciuto".into());
            }
            if id.is_empty() || id.chars().any(|c| c.is_control()) || id.len() > 200 {
                return Err("Nome non valido".into());
            }
            let ap = st.local.applied.entry(tid.into()).or_default();
            if !ap.contains(&id) {
                ap.push(id.clone());
            }
            let d = st.disabled.entry(tid.into()).or_default();
            d.retain(|x| x != &id);
            if body["disabled"].as_bool().unwrap_or(false) {
                d.push(id);
            }
            save_state(&st)?;
        }
        "/api/skill/files" => {
            let dir = skill_dir(s(&body, "slug"))?;
            let mut files = vec![];
            collect(&dir, &dir, &mut files);
            files.sort();
            let list: Vec<Value> = files.iter().map(|(rel, p)| {
                let md = fs::metadata(p).ok();
                json!({"path": rel, "size": md.as_ref().map(|m| m.len()).unwrap_or(0), "text": is_text(p), "exec": md.map(|m| m.permissions().mode() & 0o111 != 0).unwrap_or(false)})
            }).collect();
            return Ok(Value::Array(list));
        }
        "/api/skill/file" => {
            let dir = skill_dir(s(&body, "slug"))?;
            let p = dir.join(rel_ok(s(&body, "path"))?);
            if !is_text(&p) {
                return Err("File binario o troppo grande: non modificabile da qui".into());
            }
            return Ok(json!({"content": read(&p).ok_or("File illeggibile")?}));
        }
        "/api/skill/file/save" => {
            let dir = skill_dir(s(&body, "slug"))?;
            let rel = s(&body, "path");
            if rel == "SKILL.md" {
                return Err("SKILL.md si salva dall'editor principale".into());
            }
            let content = s(&body, "content");
            if content.len() > 1_000_000 {
                return Err("File troppo grande (max 1 MB)".into());
            }
            let p = dir.join(rel_ok(rel)?);
            if p.exists() && !is_text(&p) {
                return Err("File binario: non modificabile da qui".into());
            }
            write(&p, content)?;
        }
        "/api/skill/file/delete" => {
            let dir = skill_dir(s(&body, "slug"))?;
            let rel = s(&body, "path");
            if rel == "SKILL.md" {
                return Err("SKILL.md non si può eliminare: elimina la skill".into());
            }
            let p = dir.join(rel_ok(rel)?);
            fs::remove_file(&p).map_err(|e| e.to_string())?;
            let mut par = p.parent().map(|x| x.to_path_buf());
            while let Some(d) = par {
                if d == dir || fs::remove_dir(&d).is_err() {
                    break;
                }
                par = d.parent().map(|x| x.to_path_buf());
            }
        }
        "/api/gh/import" => {
            gh_import(&body)?;
            do_sync = false;
        }
        "/api/gh/update" => gh_update(&body)?,
        "/api/settings/save" => {
            let mut c = load_settings();
            if let Some(th) = body["theme"].as_str() {
                if !["auto", "light", "dark"].contains(&th) {
                    return Err("Tema non valido".into());
                }
                c.theme = th.into();
            }
            if let Some(l) = body["lang"].as_str() {
                if !["auto", "it", "en"].contains(&l) {
                    return Err("Lingua non valida".into());
                }
                c.lang = l.into();
            }
            if let Some(h) = body["headroom"].as_bool() {
                c.headroom = h;
            }
            save_settings(&c)?;
            do_sync = false;
        }
        "/api/git/connect" => {
            let url = s(&body, "url").trim().to_string();
            let branch = {
                let b = s(&body, "branch").trim();
                if b.is_empty() {
                    "main".to_string()
                } else {
                    b.to_string()
                }
            };
            valid_remote(&url)?;
            let r = git_connect(&url, &branch, s(&body, "mode"))?;
            if r["needsChoice"] == true {
                return Ok(r);
            }
        }
        "/api/git/disconnect" => {
            let mut c = load_settings();
            c.git_url.clear();
            c.git_auto = false;
            save_settings(&c)?;
            if data_dir().join(".git").exists() {
                let _ = git(&["remote", "remove", "origin"]);
            }
            gst(|g| g.error = None);
            do_sync = false;
        }
        "/api/git/auto" => {
            let mut c = load_settings();
            if c.git_url.is_empty() {
                return Err("Collega prima un repository".into());
            }
            c.git_auto = body["auto"].as_bool().unwrap_or(false);
            save_settings(&c)?;
            do_sync = false;
        }
        "/api/git/now" => git_sync_now()?,
        "/api/git/pull" => git_pull()?,
        "/api/git/replace-local" => git_replace_local()?,
        "/api/git/force-push" => git_force_push()?,
        "/api/provider" => return provider_view(s(&body, "id")),
        "/api/file" => {
            let p = s(&body, "path");
            if !SEEN
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|x| x == p)
            {
                return Err("File non consentito".into());
            }
            let c = read(Path::new(p)).ok_or("File illeggibile")?;
            return Ok(json!({"content": c.chars().take(200_000).collect::<String>()}));
        }
        "/api/sync" => {}
        _ if path.starts_with("/api/item/") || path == "/api/adopt" => {
            if let Some(r) = items::api(path, &body, &mut st)? {
                return Ok(r);
            }
            do_sync = path != "/api/item/import";
        }
        _ => return Err("operazione sconosciuta".into()),
    }
    // Git o un ripristino possono aver portato un file danneggiato: mai sincronizzare partendo da lì
    check_stores()?;
    let st = load_state();
    let force: Force = body["force"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|f| {
                    (
                        f["target"].as_str().unwrap_or("").to_string(),
                        f["kind"].as_str().unwrap_or("skill").to_string(),
                        f["slug"].as_str().unwrap_or("").to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let focus = match path {
        "/api/sync" | "/api/target" => None,
        _ => Some(s(&body, "slug")),
    };
    let report = if do_sync {
        sync(&st, &force, focus)
    } else {
        Value::Null
    };
    if do_sync {
        let mut st3 = load_state();
        let act = active_targets(&st3);
        st3.local.applied = PROVIDERS
            .iter()
            .map(|p| {
                (
                    p.0.to_string(),
                    desired_disabled(&st3, p.0, &act).into_iter().collect(),
                )
            })
            .collect();
        save_local(&st3.local)?;
    }
    if !(path.starts_with("/api/git/") || path.starts_with("/api/settings")) {
        git_autosave(&commit_msg(path, &body));
    }
    if do_sync && (path == "/api/sync" || report["changed"].as_u64().unwrap_or(0) > 0) {
        let mut st2 = load_state();
        st2.local.last_sync = now();
        save_local(&st2.local)?;
    }
    Ok(full_state(report))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn call(p: &str, b: Value) -> Value {
        api(p, b).unwrap_or_else(|e| json!({"error": e}))
    }
    fn st(v: &Value, tid: &str, kind: &str, slug: &str) -> String {
        v["targets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == tid)
            .map(|t| {
                let _ = (kind, slug);
                t["diffs"].to_string()
            })
            .unwrap()
    }

    /// UNISON_HOME è globale al processo: un test alla volta.
    static TEST: Mutex<()> = Mutex::new(());
    fn temp_home(name: &str) -> PathBuf {
        let tmp = std::env::temp_dir().join(format!("unison-{}-{}", name, new_id()));
        fs::create_dir_all(&tmp).unwrap();
        let tmp = fs::canonicalize(tmp).unwrap();
        std::env::set_var("UNISON_HOME", &tmp);
        tmp
    }
    fn ok(p: &str, b: Value) -> Value {
        api(p, b).unwrap_or_else(|e| panic!("{p}: {e}"))
    }
    fn put(p: PathBuf, t: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, t).unwrap();
    }
    fn text(p: PathBuf) -> String {
        fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
    }
    fn states(v: &Value, tid: &str) -> Vec<String> {
        let t = v["targets"].as_array().unwrap();
        let t = t.iter().find(|t| t["id"] == tid).unwrap();
        t["diffs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| format!("{}/{}:{}", s(d, "kind"), s(d, "slug"), s(d, "state")))
            .collect()
    }
    fn backup_named(prefix: &str) -> Option<String> {
        let l = api("/api/backups/list", json!({})).unwrap();
        l.as_array()
            .unwrap()
            .iter()
            .map(|b| s(b, "name").to_string())
            .find(|n| n.starts_with(prefix))
    }

    #[test]
    fn local_changes_are_never_lost() {
        let _t = TEST.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = temp_home("safety");
        fs::create_dir_all(tmp.join(".claude")).unwrap();
        let md = |b: &str| format!("---\nname: demo\ndescription: d\n---\n{b}\n");
        ok(
            "/api/skill",
            json!({"slug": "demo", "isNew": true, "content": md("v1")}),
        );
        ok(
            "/api/skill/toggle",
            json!({"slug": "demo", "enabled": true}),
        );
        let dep = tmp.join(".claude/skills/demo");
        let arc = skills_dir().join("demo");

        // modificata nel provider: né un'altra azione né il Sync la toccano
        put(dep.join("SKILL.md"), &md("mia modifica"));
        let r = ok("/api/sync", json!({}));
        assert_eq!(states(&r, "claudeAgent"), ["skill/demo:modified"]);
        assert!(r["report"]["skipped"].to_string().contains("demo"));
        assert!(text(dep.join("SKILL.md")).contains("mia modifica"));
        let r = ok("/api/prompt", json!({"name": "x", "text": "y"}));
        assert!(
            r["report"]["skipped"].as_array().unwrap().is_empty(),
            "avviso solo dove serve"
        );
        let d = ok(
            "/api/diff",
            json!({"target": "claudeAgent", "kind": "skill", "slug": "demo"}),
        );
        assert!(
            s(&d[0], "before").contains("mia modifica") && s(&d[0], "after").contains("v1"),
            "{d}"
        );
        // riportala in archivio
        let r = ok(
            "/api/adopt",
            json!({"kind": "skill", "target": "claudeAgent", "slug": "demo"}),
        );
        assert_eq!(r["diffCount"], 0, "{r}");
        assert!(text(arc.join("SKILL.md")).contains("mia modifica"));
        // dopo l'adozione gli aggiornamenti dell'archivio tornano a propagarsi
        ok("/api/skill", json!({"slug": "demo", "content": md("v2")}));
        assert!(text(dep.join("SKILL.md")).contains("v2"));

        // sovrascrittura decisa dall'utente: backup completo di file nascosti e collegamenti
        put(dep.join("SKILL.md"), &md("altra"));
        put(dep.join(".venv/cfg"), "x");
        std::os::unix::fs::symlink("SKILL.md", dep.join("link")).unwrap();
        ok(
            "/api/sync",
            json!({"force": [{"target": "claudeAgent", "slug": "demo"}]}),
        );
        assert!(text(dep.join("SKILL.md")).contains("v2") && !dep.join(".venv").exists());
        let b = backup_named("claudeAgent-demo").unwrap();
        assert_eq!(text(backups_dir().join(&b).join(".venv/cfg")), "x");
        assert!(backups_dir().join(&b).join("link").is_symlink());
        // ripristino: torna in archivio e da lì nel provider
        ok("/api/backups/restore", json!({"name": b}));
        assert!(text(arc.join("SKILL.md")).contains("altra"));
        assert!(text(dep.join("SKILL.md")).contains("altra"));
        for bad in ["../x", ".x", "", "inesistente"] {
            assert!(api("/api/backups/restore", json!({"name": bad})).is_err());
        }

        // copia della 1.0.0 (marcatore senza impronta): si aggiorna, ma con backup
        put(dep.join("SKILL.md"), &md("vecchia"));
        put(dep.join(MARKER), "Gestita da Unison.\n");
        ok("/api/sync", json!({}));
        assert!(text(dep.join("SKILL.md")).contains("altra"));
        assert!(marker_hash(&dep).is_some());
        // file generati dagli script: non sono modifiche
        put(dep.join("__pycache__/a.pyc"), "x");
        assert_eq!(ok("/api/state", json!({}))["diffCount"], 0);
        // eliminazione dall'archivio: recuperabile
        ok("/api/skill/delete", json!({"slug": "demo"}));
        assert!(!dep.exists() && !arc.exists());
        ok(
            "/api/backups/restore",
            json!({"name": backup_named("skill-demo").unwrap()}),
        );
        assert!(arc.join("SKILL.md").exists());

        // file del provider illeggibile come testo: ci si ferma invece di svuotarlo
        fs::write(tmp.join(".claude/CLAUDE.md"), [0xff, 0xfe, 0x00]).unwrap();
        let r = ok(
            "/api/prompt",
            json!({"name": "p", "text": "t", "activate": true}),
        );
        assert!(!r["report"]["skipped"].as_array().unwrap().is_empty());
        assert_eq!(
            fs::read(tmp.join(".claude/CLAUDE.md")).unwrap(),
            [0xff, 0xfe, 0x00]
        );
        // dotfile collegato: si scrive nel file vero, con i suoi permessi
        fs::remove_file(tmp.join(".claude/CLAUDE.md")).unwrap();
        put(tmp.join("dotfiles/claude.md"), "mio\n");
        fs::set_permissions(
            tmp.join("dotfiles/claude.md"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            tmp.join("dotfiles/claude.md"),
            tmp.join(".claude/CLAUDE.md"),
        )
        .unwrap();
        ok("/api/sync", json!({}));
        assert!(tmp.join(".claude/CLAUDE.md").is_symlink());
        assert!(text(tmp.join("dotfiles/claude.md")).contains("UNISON:BEGIN"));
        let mode = fs::metadata(tmp.join("dotfiles/claude.md"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn damaged_archive_stops_everything() {
        let _t = TEST.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = temp_home("damaged");
        // stato della 1.0.0: i campi locali migrano in local.json
        put(
            data_dir().join("state.json"),
            r#"{"enabledSkills":["a"],"targets":{"codex":true},"lastSync":7,"applied":{}}"#,
        );
        let mut st = load_state();
        assert!(st.local.targets["codex"] && st.local.last_sync == 7);
        st.enabled_skills.push("b".into());
        save_state(&st).unwrap();
        assert!(!text(data_dir().join("state.json")).contains("targets"));
        assert!(load_state().local.targets["codex"] && load_state().local.last_sync == 7);

        put(data_dir().join("prompts.json"), "{\"a\": {\"name\"");
        for p in ["/api/state", "/api/sync", "/api/prompt"] {
            let e = api(p, json!({"name": "n", "text": "t"})).unwrap_err();
            assert!(e.contains("prompts.json"), "{e}");
        }
        assert_eq!(
            text(data_dir().join("prompts.json")),
            "{\"a\": {\"name\"",
            "mai sovrascritto"
        );
        assert!(api("/api/store/reset", json!({"file": "state.json"})).is_err());
        ok("/api/store/reset", json!({"file": "prompts.json"}));
        let copy = fs::read_dir(backups_dir()).unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("corrupt-prompts.json")
        });
        assert!(copy);

        // si riparte da vuoto senza togliere ciò che è già nei provider
        fs::create_dir_all(tmp.join(".claude")).unwrap();
        ok(
            "/api/skill",
            json!({"slug": "demo", "isNew": true, "content": "---\ndescription: d\n---\nx"}),
        );
        ok(
            "/api/skill/toggle",
            json!({"slug": "demo", "enabled": true}),
        );
        ok(
            "/api/prompt",
            json!({"name": "p", "text": "regole", "activate": true}),
        );
        for (kind, extra) in [
            ("command", json!({"content": "fai"})),
            (
                "mcp",
                json!({"server": {"transport": "stdio", "command": "foo"}}),
            ),
        ] {
            let mut b = json!({"kind": kind, "slug": "c", "isNew": true});
            b.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            ok("/api/item/save", b);
            ok(
                "/api/item/toggle",
                json!({"kind": kind, "slug": "c", "enabled": true}),
            );
        }
        for f in ["state.json", items::MCP_FILE] {
            put(data_dir().join(f), "{rotto");
            ok("/api/store/reset", json!({"file": f}));
            ok("/api/sync", json!({}));
            assert!(tmp.join(".claude/skills/demo/SKILL.md").exists(), "{f}");
            assert!(tmp.join(".claude/commands/c.md").exists(), "{f}");
            assert!(
                text(tmp.join(".claude/CLAUDE.md")).contains("regole"),
                "{f}"
            );
            assert!(text(tmp.join(".claude.json")).contains("foo"), "{f}");
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn commands_agents_and_mcp() {
        let _t = TEST.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = temp_home("items");
        for d in [".claude", ".gemini/config", ".config/opencode", ".codex"] {
            fs::create_dir_all(tmp.join(d)).unwrap();
        }
        put(tmp.join(".gemini/GEMINI.md"), "");
        // ---- subagent: formato originale su Claude, tradotto altrove ----
        let md = "---\nname: x\ndescription: \"Rivede: il codice\"\ntools: Read, Grep\nmodel: opus\n---\n\nSei un \"revisore\".\nRiga 2\n";
        ok(
            "/api/item/save",
            json!({"kind": "agent", "slug": "rev", "isNew": true, "content": md}),
        );
        let r = ok(
            "/api/item/toggle",
            json!({"kind": "agent", "slug": "rev", "enabled": true}),
        );
        assert_eq!(r["diffCount"], 0, "{r}");
        assert_eq!(
            r["items"]["agent"]["list"][0]["claudeOnly"],
            json!(["model", "tools"])
        );
        let cl = text(tmp.join(".claude/agents/rev.md"));
        assert!(cl.contains("name: rev") && cl.contains("tools: Read"));
        let oc = text(tmp.join(".config/opencode/agents/rev.md"));
        assert!(
            oc.contains("mode: subagent") && !oc.contains("model:"),
            "{oc}"
        );
        assert!(oc.contains("description: \"Rivede: il codice\""));
        assert!(text(tmp.join(".gemini/config/agents/rev.md")).contains("name: rev"));
        let cx: toml_edit::DocumentMut = text(tmp.join(".codex/agents/rev.toml")).parse().unwrap();
        assert_eq!(
            cx["developer_instructions"].as_str(),
            Some("Sei un \"revisore\".\nRiga 2")
        );
        // ---- comandi: Antigravity non li prevede; un file non nostro resta intatto ----
        put(tmp.join(".codex/prompts/pr.md"), "mio");
        ok(
            "/api/item/save",
            json!({"kind": "command", "slug": "pr", "isNew": true, "content": "Apri una PR: $ARGUMENTS\n"}),
        );
        let r = ok(
            "/api/item/toggle",
            json!({"kind": "command", "slug": "pr", "enabled": true}),
        );
        assert_eq!(states(&r, "codex"), ["command/pr:conflict"]);
        assert_eq!(text(tmp.join(".codex/prompts/pr.md")), "mio");
        assert!(tmp.join(".config/opencode/commands/pr.md").exists());
        assert!(!r["items"]["command"]["targets"]
            .to_string()
            .contains("antigravity"));
        ok(
            "/api/sync",
            json!({"force": [{"target": "codex", "kind": "command", "slug": "pr"}]}),
        );
        assert!(text(tmp.join(".codex/prompts/pr.md")).contains("Apri una PR"));
        assert!(backup_named("pr.md").is_some());
        // modificato nel provider -> riportato in archivio
        put(tmp.join(".claude/commands/pr.md"), "Versione nuova\n");
        let r = ok("/api/state", json!({}));
        assert_eq!(states(&r, "claudeAgent"), ["command/pr:modified"]);
        let r = ok(
            "/api/adopt",
            json!({"kind": "command", "target": "claudeAgent", "slug": "pr"}),
        );
        assert_eq!(r["diffCount"], 0, "{r}");
        assert_eq!(text(tmp.join(".codex/prompts/pr.md")), "Versione nuova\n");
        // override e rimozione
        ok(
            "/api/item/override",
            json!({"kind": "command", "slug": "pr", "target": "codex", "enabled": false}),
        );
        assert!(!tmp.join(".codex/prompts/pr.md").exists());
        ok("/api/item/delete", json!({"kind": "command", "slug": "pr"}));
        assert!(!tmp.join(".claude/commands/pr.md").exists());
        for bad in ["../x", "A b", ""] {
            assert!(api(
                "/api/item/save",
                json!({"kind": "command", "slug": bad, "isNew": true, "content": "x"})
            )
            .is_err());
        }

        // ---- MCP ----
        put(
            tmp.join(".claude.json"),
            r#"{"numStartups": 3, "cost": 0.1234567890123, "mcpServers": {"mio": {"type": "stdio", "command": "foo", "env": {"TOKEN": "segreto-1"}}}}"#,
        );
        fs::set_permissions(tmp.join(".claude.json"), fs::Permissions::from_mode(0o600)).unwrap();
        put(
            tmp.join(".codex/config.toml"),
            "# commento\nmodel = \"x\"\n\n[tui]\ntheme = \"dark\"\n",
        );
        ok(
            "/api/disable",
            json!({"target": "codex", "id": "pdf", "disabled": true}),
        );
        // import: il valore riservato resta fuori da mcp.json e dalle risposte
        let c = ok("/api/item/candidates", json!({"kind": "mcp"}));
        assert_eq!(c.as_array().unwrap().len(), 1);
        ok(
            "/api/item/import",
            json!({"kind": "mcp", "target": "claudeAgent", "slug": "mio"}),
        );
        ok(
            "/api/item/save",
            json!({"kind": "mcp", "slug": "web", "isNew": true, "server": {"transport": "http", "url": "https://e.com/mcp", "vars": [{"key": "Authorization", "value": "Bearer segreto-2"}]}}),
        );
        ok(
            "/api/item/toggle",
            json!({"kind": "mcp", "slug": "mio", "enabled": true}),
        );
        let r = ok(
            "/api/item/toggle",
            json!({"kind": "mcp", "slug": "web", "enabled": true}),
        );
        assert_eq!(r["diffCount"], 0, "{r}");
        assert!(!r.to_string().contains("segreto"));
        assert!(!text(data_dir().join(items::MCP_FILE)).contains("segreto"));
        let secrets = data_dir().join(items::SECRETS_FILE);
        assert_eq!(
            fs::metadata(&secrets).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let cj: Value = serde_json::from_str(&text(tmp.join(".claude.json"))).unwrap();
        assert!(cj["numStartups"] == 3 && cj["cost"] == json!(0.1234567890123));
        assert_eq!(
            cj["mcpServers"]["web"],
            json!({"type": "http", "url": "https://e.com/mcp", "headers": {"Authorization": "Bearer segreto-2"}})
        );
        assert_eq!(
            fs::metadata(tmp.join(".claude.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let oj: Value =
            serde_json::from_str(&text(tmp.join(".config/opencode/opencode.json"))).unwrap();
        assert_eq!(
            oj["mcp"]["servers"]["mio"],
            json!({"type": "local", "command": ["foo"], "environment": {"TOKEN": "segreto-1"}})
        );
        let aj: Value =
            serde_json::from_str(&text(tmp.join(".gemini/config/mcp_config.json"))).unwrap();
        assert_eq!(aj["mcpServers"]["web"]["serverUrl"], "https://e.com/mcp");
        let ct = text(tmp.join(".codex/config.toml"));
        let cx: toml_edit::DocumentMut = ct.parse().unwrap();
        assert_eq!(
            cx["mcp_servers"]["mio"]["env"]["TOKEN"].as_str(),
            Some("segreto-1")
        );
        assert!(
            ct.starts_with("# commento") && ct.trim_end().ends_with(TOML_END),
            "{ct}"
        );
        // le due sezioni gestite in config.toml non si pestano i piedi
        let r = ok(
            "/api/disable",
            json!({"target": "codex", "id": "pdf", "disabled": false}),
        );
        assert_eq!(r["diffCount"], 0, "{r}");
        assert!(text(tmp.join(".codex/config.toml")).contains("[mcp_servers.web"));
        // la CLI riscrive la voce aggiungendo i predefiniti: non è una modifica
        let mut aj2 = aj.clone();
        aj2["mcpServers"]["web"]["disabled"] = json!(false);
        put(tmp.join(".gemini/config/mcp_config.json"), &aj2.to_string());
        assert_eq!(ok("/api/state", json!({}))["diffCount"], 0);
        // modifica esterna: segnalata, con i valori nascosti nel confronto
        aj2["mcpServers"]["web"]["headers"]["Authorization"] = json!("Bearer segreto-3");
        put(tmp.join(".gemini/config/mcp_config.json"), &aj2.to_string());
        let r = ok("/api/sync", json!({}));
        assert_eq!(states(&r, "antigravity"), ["mcp/web:modified"]);
        let d = ok(
            "/api/diff",
            json!({"target": "antigravity", "kind": "mcp", "slug": "web"}),
        );
        assert!(!d.to_string().contains("segreto") && d[0]["before"] != d[0]["after"]);
        ok(
            "/api/adopt",
            json!({"kind": "mcp", "target": "antigravity", "slug": "web"}),
        );
        assert!(text(tmp.join(".claude.json")).contains("segreto-3"));
        // salvataggio senza riscrivere il valore: si conserva
        ok(
            "/api/item/save",
            json!({"kind": "mcp", "slug": "web", "server": {"transport": "http", "url": "https://e.com/v2", "vars": [{"key": "Authorization", "value": ""}]}}),
        );
        let cj: Value = serde_json::from_str(&text(tmp.join(".claude.json"))).unwrap();
        assert!(
            cj["mcpServers"]["web"]["url"] == "https://e.com/v2"
                && cj["mcpServers"]["web"]["headers"]["Authorization"] == "Bearer segreto-3"
        );
        // altro Mac: definizione senza valori -> non si scrive nulla di incompleto
        fs::remove_file(&secrets).unwrap();
        let r = ok("/api/sync", json!({}));
        assert!(states(&r, "claudeAgent").contains(&"mcp/web:values".to_string()));
        assert!(text(tmp.join(".claude.json")).contains("segreto-3"));
        // i segreti non entrano nel repository
        git_init("main").unwrap();
        commit_all("t").unwrap();
        let files = super::git(&["ls-files"]).unwrap();
        assert!(files.contains("mcp.json") && files.contains("agents/rev.md"));
        assert!(
            !files.contains("secret") && !files.contains("local.json"),
            "{files}"
        );
        // spegnimento: via solo le nostre voci
        ok("/api/item/delete", json!({"kind": "mcp", "slug": "web"}));
        ok(
            "/api/item/toggle",
            json!({"kind": "mcp", "slug": "mio", "enabled": false}),
        );
        let cj: Value = serde_json::from_str(&text(tmp.join(".claude.json"))).unwrap();
        assert!(cj["mcpServers"].as_object().unwrap().is_empty() && cj["numStartups"] == 3);
        let ct = text(tmp.join(".codex/config.toml"));
        assert_eq!(ct, "# commento\nmodel = \"x\"\n\n[tui]\ntheme = \"dark\"\n");
        assert!(!text(tmp.join(".config/opencode/opencode.json")).contains("mcp"));
        // configurazione non valida: errore, file intatto
        put(tmp.join(".codex/config.toml"), "= rotto");
        put(secrets, r#"{"mio":{"TOKEN":"s"}}"#);
        let r = ok(
            "/api/item/toggle",
            json!({"kind": "mcp", "slug": "mio", "enabled": true}),
        );
        assert_eq!(states(&r, "codex"), ["mcp/mio:error"]);
        assert_eq!(text(tmp.join(".codex/config.toml")), "= rotto");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn end_to_end() {
        let _t = TEST.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("unisontest-{}", now()));
        fs::create_dir_all(tmp.join(".claude/skills/preesistente")).unwrap();
        fs::write(
            tmp.join(".claude/skills/preesistente/SKILL.md"),
            "---\nname: preesistente\ndescription: mia\n---\nx",
        )
        .unwrap();
        fs::write(tmp.join(".claude/CLAUDE.md"), "# le mie regole\nciao\n").unwrap();
        std::env::set_var("UNISON_HOME", &tmp);
        for t in ["claudeAgent", "antigravity", "opencode"] {
            call("/api/target", json!({"id": t, "active": true}));
        }

        // creazione + attivazione skill
        let r = call(
            "/api/skill",
            json!({"slug": "demo", "isNew": true, "content": "---\nname: sbagliato\ndescription: prova\n---\n# Demo"}),
        );
        assert!(r["error"].is_null(), "{r}");
        call(
            "/api/skill/toggle",
            json!({"slug": "demo", "enabled": true}),
        );
        for sk in [".claude/skills", ".gemini/config/skills", ".agents/skills"] {
            let t = fs::read_to_string(tmp.join(sk).join("demo/SKILL.md")).unwrap();
            assert!(t.contains("name: demo"), "name normalizzato");
            assert!(tmp.join(sk).join("demo/.unison").exists());
        }
        assert!(
            !tmp.join(".codex").exists(),
            "codex non attivo: non si tocca"
        );
        // modifica propagata
        call(
            "/api/skill",
            json!({"slug": "demo", "content": "---\nname: demo\ndescription: v2\n---\n# Demo v2"}),
        );
        assert!(
            fs::read_to_string(tmp.join(".gemini/config/skills/demo/SKILL.md"))
                .unwrap()
                .contains("v2")
        );
        // disattivazione = rimozione ovunque, ma la skill preesistente resta
        call(
            "/api/skill/toggle",
            json!({"slug": "demo", "enabled": false}),
        );
        assert!(!tmp.join(".claude/skills/demo").exists());
        assert!(tmp.join(".claude/skills/preesistente/SKILL.md").exists());
        // conflitto: skill in archivio con lo stesso nome di una non gestita
        call(
            "/api/skill",
            json!({"slug": "preesistente", "isNew": true, "content": "---\nname: preesistente\ndescription: archivio\n---\nnuova"}),
        );
        let r = call(
            "/api/skill/toggle",
            json!({"slug": "preesistente", "enabled": true}),
        );
        assert!(r["report"]["skipped"].to_string().contains("preesistente"));
        assert!(
            fs::read_to_string(tmp.join(".claude/skills/preesistente/SKILL.md"))
                .unwrap()
                .contains("mia"),
            "non sovrascritta"
        );
        let r = call(
            "/api/sync",
            json!({"force": [{"target": "claudeAgent", "slug": "preesistente"}]}),
        );
        assert!(
            fs::read_to_string(tmp.join(".claude/skills/preesistente/SKILL.md"))
                .unwrap()
                .contains("nuova"),
            "{r}"
        );
        // drift: qualcuno cancella una skill gestita -> Sync la ripristina
        fs::remove_dir_all(tmp.join(".gemini/config/skills/preesistente")).unwrap();
        let r = call("/api/state", Value::Null);
        assert!(
            r["diffCount"].as_u64().unwrap() >= 1,
            "{}",
            st(&r, "antigravity", "", "")
        );
        let r = call("/api/sync", json!({}));
        assert_eq!(r["diffCount"], 0, "{r}");

        // system prompt: blocco gestito, contenuto utente preservato
        let p1 = call(
            "/api/prompt",
            json!({"name": "Uno", "text": "Rispondi in italiano.", "activate": true}),
        );
        let id1 = p1["prompts"][0]["id"].as_str().unwrap().to_string();
        let c = fs::read_to_string(tmp.join(".claude/CLAUDE.md")).unwrap();
        assert!(
            c.starts_with(BEGIN)
                && c.contains("Rispondi in italiano.")
                && c.contains("# le mie regole")
        );
        assert!(fs::read_to_string(tmp.join(".gemini/GEMINI.md"))
            .unwrap()
            .contains("Rispondi in italiano."));
        // un solo prompt attivo: cambiando, il vecchio sparisce
        let p2 = call(
            "/api/prompt",
            json!({"name": "Due", "text": "Sii conciso.", "activate": true}),
        );
        let _ = p2;
        let c = fs::read_to_string(tmp.join(".claude/CLAUDE.md")).unwrap();
        assert!(
            c.contains("Sii conciso.")
                && !c.contains("italiano")
                && c.matches("UNISON:BEGIN").count() == 1
        );
        // nessun prompt attivo -> file originale ripristinato, file creato da noi eliminato
        call("/api/prompt/activate", json!({"id": null}));
        assert_eq!(
            fs::read_to_string(tmp.join(".claude/CLAUDE.md"))
                .unwrap()
                .trim(),
            "# le mie regole\nciao"
        );
        assert!(!tmp.join(".gemini/GEMINI.md").exists());
        // target disattivato -> pulizia
        call("/api/prompt/activate", json!({"id": id1}));
        call("/api/target", json!({"id": "opencode", "active": false}));
        assert!(
            !tmp.join(".config/opencode/AGENTS.md").exists()
                && !tmp.join(".agents/skills/preesistente").exists()
        );
        // eliminazione skill = rimozione ovunque
        call("/api/skill/delete", json!({"slug": "preesistente"}));
        assert!(!tmp.join(".claude/skills/preesistente").exists());
        // import
        fs::create_dir_all(tmp.join(".claude/skills/mia")).unwrap();
        fs::write(
            tmp.join(".claude/skills/mia/SKILL.md"),
            "---\nname: mia\ndescription: d\n---\n",
        )
        .unwrap();
        assert_eq!(import_candidates().as_array().unwrap().len(), 1);
        call(
            "/api/import",
            json!({"target": "claudeAgent", "slug": "mia"}),
        );
        assert!(skills_dir().join("mia/SKILL.md").exists());
        // validazioni
        assert!(api(
            "/api/skill",
            json!({"slug": "../x", "isNew": true, "content": "---\ndescription: a\n---"})
        )
        .is_err());
        assert!(api(
            "/api/skill",
            json!({"slug": "ok", "isNew": true, "content": "niente frontmatter"})
        )
        .is_err());
        // ---- override per provider ----
        call(
            "/api/skill/toggle",
            json!({"slug": "demo", "enabled": true}),
        );
        assert!(
            tmp.join(".claude/skills/demo/.unison").exists()
                && tmp.join(".gemini/config/skills/demo/.unison").exists()
        );
        call(
            "/api/override",
            json!({"target": "antigravity", "slug": "demo", "enabled": false}),
        );
        assert!(
            !tmp.join(".gemini/config/skills/demo").exists()
                && tmp.join(".claude/skills/demo").exists(),
            "override solo su antigravity"
        );
        call(
            "/api/skill/toggle",
            json!({"slug": "demo", "enabled": false}),
        );
        assert!(!tmp.join(".claude/skills/demo").exists());
        call(
            "/api/override",
            json!({"target": "antigravity", "slug": "demo", "enabled": true}),
        );
        assert!(
            tmp.join(".gemini/config/skills/demo").exists()
                && !tmp.join(".claude/skills/demo").exists(),
            "attiva solo qui"
        );
        call(
            "/api/override",
            json!({"target": "antigravity", "slug": "demo"}),
        );
        assert!(
            !tmp.join(".gemini/config/skills/demo").exists(),
            "override rimosso: segue il globale"
        );
        // override prompt
        let r = call(
            "/api/prompt",
            json!({"name": "Tre", "text": "Solo per claude."}),
        );
        let id3 = r["prompts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "Tre")
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        call(
            "/api/prompt/override",
            json!({"target": "claudeAgent", "id": id3}),
        );
        assert!(fs::read_to_string(tmp.join(".claude/CLAUDE.md"))
            .unwrap()
            .contains("Solo per claude."));
        assert!(fs::read_to_string(tmp.join(".gemini/GEMINI.md"))
            .unwrap()
            .contains("Rispondi in italiano."));
        call(
            "/api/prompt/override",
            json!({"target": "claudeAgent", "id": ""}),
        );
        assert!(!fs::read_to_string(tmp.join(".claude/CLAUDE.md"))
            .unwrap()
            .contains("UNISON"));
        call("/api/prompt/override", json!({"target": "claudeAgent"}));
        assert!(fs::read_to_string(tmp.join(".claude/CLAUDE.md"))
            .unwrap()
            .contains("Rispondi in italiano."));
        // vista provider + eliminazione skill locale (con backup)
        fs::create_dir_all(tmp.join(".claude/skills/locale")).unwrap();
        fs::write(
            tmp.join(".claude/skills/locale/SKILL.md"),
            "---\nname: locale\ndescription: x\n---\n",
        )
        .unwrap();
        let v = call("/api/provider", json!({"id": "claudeAgent"}));
        let kinds: Vec<String> = v["skills"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| {
                format!(
                    "{}:{}",
                    x["slug"].as_str().unwrap(),
                    x["kind"].as_str().unwrap()
                )
            })
            .collect();
        assert!(
            kinds.contains(&"locale:local".to_string()) && kinds.contains(&"demo:hub".to_string()),
            "{kinds:?}"
        );
        let path = v["skills"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["slug"] == "locale")
            .unwrap()["path"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(call("/api/file", json!({"path": path}))["content"]
            .as_str()
            .unwrap()
            .contains("name: locale"));
        assert!(api("/api/file", json!({"path": "/etc/passwd"})).is_err());
        assert!(api(
            "/api/local/delete",
            json!({"target": "claudeAgent", "slug": "../x"})
        )
        .is_err());
        call(
            "/api/local/delete",
            json!({"target": "claudeAgent", "slug": "locale"}),
        );
        assert!(!tmp.join(".claude/skills/locale").exists());
        assert!(
            fs::read_dir(tmp.join("Library/Application Support/Unison/backups"))
                .unwrap()
                .flatten()
                .any(|e| e
                    .file_name()
                    .to_string_lossy()
                    .contains("claudeAgent-locale"))
        );
        // ---- cartella condivisa .agents/skills (OpenCode + Codex) ----
        call(
            "/api/skill/toggle",
            json!({"slug": "demo", "enabled": true}),
        );
        for tt in ["opencode", "codex"] {
            call("/api/target", json!({"id": tt, "active": true}));
        }
        assert!(tmp.join(".agents/skills/demo/.unison").exists());
        call("/api/target", json!({"id": "codex", "active": false}));
        assert!(
            tmp.join(".agents/skills/demo").exists(),
            "OpenCode la usa ancora: non va rimossa"
        );
        call("/api/target", json!({"id": "opencode", "active": false}));
        assert!(
            !tmp.join(".agents/skills/demo").exists(),
            "nessuno la usa: rimossa"
        );
        call(
            "/api/skill/toggle",
            json!({"slug": "demo", "enabled": false}),
        );

        // ---- spegnere skill/plugin per provider ----
        fs::write(
            tmp.join(".claude/settings.json"),
            "{\n  \"theme\": \"auto\"\n}\n",
        )
        .unwrap();
        fs::create_dir_all(tmp.join(".claude/skills/loc2")).unwrap();
        fs::write(
            tmp.join(".claude/skills/loc2/SKILL.md"),
            "---\nname: loc2\ndescription: x\n---\n",
        )
        .unwrap();
        let r = call(
            "/api/disable",
            json!({"target": "claudeAgent", "id": "loc2", "disabled": true}),
        );
        assert!(r["report"]["skipped"].as_array().unwrap().is_empty(), "{r}");
        let sj: Value =
            serde_json::from_str(&fs::read_to_string(tmp.join(".claude/settings.json")).unwrap())
                .unwrap();
        assert!(
            sj["skillOverrides"]["loc2"] == "off" && sj["theme"] == "auto",
            "{sj}"
        );
        let v = call("/api/provider", json!({"id": "claudeAgent"}));
        let row = v["skills"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["slug"] == "loc2")
            .unwrap()
            .clone();
        assert!(row["canDisable"] == true && row["off"] == true);
        assert!(
            tmp.join(".claude/skills/loc2/SKILL.md").exists(),
            "i file non si toccano"
        );
        // drift: la regola sparisce a mano -> Sync la rimette
        fs::write(tmp.join(".claude/settings.json"), "{\"theme\":\"auto\"}").unwrap();
        assert!(
            call("/api/state", Value::Null)["diffCount"]
                .as_u64()
                .unwrap()
                >= 1
        );
        call("/api/sync", json!({}));
        assert!(fs::read_to_string(tmp.join(".claude/settings.json"))
            .unwrap()
            .contains("loc2"));
        call(
            "/api/disable",
            json!({"target": "claudeAgent", "id": "loc2", "disabled": false}),
        );
        let sj: Value =
            serde_json::from_str(&fs::read_to_string(tmp.join(".claude/settings.json")).unwrap())
                .unwrap();
        assert!(
            sj["skillOverrides"].is_null() && sj["theme"] == "auto",
            "{sj}"
        );

        call("/api/target", json!({"id": "opencode", "active": true}));
        call(
            "/api/disable",
            json!({"target": "opencode", "id": "esterna", "disabled": true}),
        );
        let oj: Value = serde_json::from_str(
            &fs::read_to_string(tmp.join(".config/opencode/opencode.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            oj["permissions"][0],
            json!({"action": "skill", "resource": "esterna", "effect": "deny"})
        );
        call(
            "/api/disable",
            json!({"target": "opencode", "id": "esterna", "disabled": false}),
        );
        assert!(
            !fs::read_to_string(tmp.join(".config/opencode/opencode.json"))
                .unwrap()
                .contains("esterna")
        );
        call("/api/target", json!({"id": "opencode", "active": false}));

        fs::create_dir_all(tmp.join(".codex")).unwrap();
        fs::write(
            tmp.join(".codex/config.toml"),
            "model = \"x\"\n\n[tui]\ntheme = \"dark\"\n",
        )
        .unwrap();
        call("/api/target", json!({"id": "codex", "active": true}));
        call(
            "/api/disable",
            json!({"target": "codex", "id": "pdf", "disabled": true}),
        );
        let ct = fs::read_to_string(tmp.join(".codex/config.toml")).unwrap();
        assert!(
            ct.contains("[[skills.config]]\nname = \"pdf\"\nenabled = false")
                && ct.starts_with("model = \"x\"")
                && ct.contains("[tui]"),
            "{ct}"
        );
        call(
            "/api/disable",
            json!({"target": "codex", "id": "pdf", "disabled": false}),
        );
        assert_eq!(
            fs::read_to_string(tmp.join(".codex/config.toml")).unwrap(),
            "model = \"x\"\n\n[tui]\ntheme = \"dark\"\n"
        );
        call("/api/target", json!({"id": "codex", "active": false}));

        fs::create_dir_all(tmp.join(".gemini/antigravity-cli/builtin/plugins/swarm")).unwrap();
        fs::write(
            tmp.join(".gemini/antigravity-cli/builtin/plugins/swarm/plugin.json"),
            "{\"name\":\"swarm\"}",
        )
        .unwrap();
        fs::write(
            tmp.join(".gemini/config/config.json"),
            "{\"plugins\":{\"swarm\":{\"enabled\":true}}}",
        )
        .unwrap();
        call(
            "/api/disable",
            json!({"target": "antigravity", "id": "swarm", "disabled": true}),
        );
        assert!(fs::read_to_string(tmp.join(".gemini/config/config.json"))
            .unwrap()
            .contains("false"));
        let v = call("/api/provider", json!({"id": "antigravity"}));
        assert!(v["skills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["kind"] == "plugin" && x["off"] == true));
        call(
            "/api/disable",
            json!({"target": "antigravity", "id": "swarm", "disabled": false}),
        );
        assert!(!fs::read_to_string(tmp.join(".gemini/config/config.json"))
            .unwrap()
            .contains("false"));
        // provider escluso: le sue regole di spegnimento vengono ripulite
        call(
            "/api/disable",
            json!({"target": "claudeAgent", "id": "loc2", "disabled": true}),
        );
        call("/api/target", json!({"id": "claudeAgent", "active": false}));
        assert!(!fs::read_to_string(tmp.join(".claude/settings.json"))
            .unwrap()
            .contains("loc2"));
        // ---- GitHub (repository finto in locale, niente rete) ----
        call("/api/target", json!({"id": "claudeAgent", "active": true}));
        assert!(
            parse_gh("https://github.com/a/b/tree/main/skills/x").unwrap()
                == (
                    "https://github.com/a/b.git".to_string(),
                    Some("main".to_string()),
                    "skills/x".to_string()
                )
        );
        assert!(parse_gh("a/b").is_ok() && parse_gh("git@github.com:a/b.git").is_ok());
        assert!(
            parse_gh("https://evil.com/a/b").is_err()
                && parse_gh("--upload-pack=x").is_err()
                && parse_gh("a/b/tree/--x/y").is_err()
                && parse_gh("a/b/../c").is_err()
        );
        let repo = tmp.join("fakerepo");
        fs::create_dir_all(repo.join("skills/alfa/scripts")).unwrap();
        fs::create_dir_all(repo.join("skills/Senza Desc")).unwrap();
        fs::write(
            repo.join("skills/alfa/SKILL.md"),
            "---\nname: Alfa Originale\ndescription: prima versione\n---\n\n# Alfa v1\n",
        )
        .unwrap();
        fs::write(
            repo.join("skills/alfa/scripts/run.sh"),
            "#!/bin/sh\necho ciao\n",
        )
        .unwrap();
        fs::write(
            repo.join("skills/Senza Desc/SKILL.md"),
            "---\nname: x\n---\n",
        )
        .unwrap();
        let git = |args: &[&str]| run_git(args, Some(&repo), 30).unwrap();
        git(&["init", "-q", "-b", "main"]);
        git(&["add", "-A"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "uno",
        ]);
        let scan = gh_scan_url(repo.to_str().unwrap(), None, "").unwrap();
        let sk = scan["skills"].as_array().unwrap();
        assert_eq!(sk.len(), 2);
        let alfa = sk.iter().find(|x| x["rel"] == "skills/alfa").unwrap();
        assert!(alfa["hasScripts"] == true && alfa["problem"].is_null() && alfa["slug"] == "alfa");
        let bad = sk.iter().find(|x| x["slug"] == "senza-desc").unwrap();
        assert!(
            bad["problem"].is_string(),
            "senza description: non importabile"
        );
        assert!(api("/api/gh/import", json!({"cloneId": scan["cloneId"], "items": [{"rel": "skills/Senza Desc", "slug": "senza-desc"}]})).is_err());
        assert!(api(
            "/api/gh/import",
            json!({"cloneId": scan["cloneId"], "items": [{"rel": "../..", "slug": "evil"}]})
        )
        .is_err());
        assert!(api("/api/gh/import", json!({"cloneId": "../x", "items": []})).is_err());
        let r = call(
            "/api/gh/import",
            json!({"cloneId": scan["cloneId"], "items": [{"rel": "skills/alfa", "slug": "alfa"}]}),
        );
        assert!(r["error"].is_null(), "{r}");
        let a = r["skills"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["slug"] == "alfa")
            .unwrap()
            .clone();
        assert!(
            a["enabled"] == false
                && a["modified"] == false
                && a["source"]["commit"].is_string()
                && a["content"].as_str().unwrap().contains("name: alfa")
        );
        assert!(
            !tmp.join(".claude/skills/alfa").exists(),
            "importata ma disattiva"
        );
        // modifica di un file aggiuntivo + attivazione: la copia nei provider si aggiorna
        call(
            "/api/skill/toggle",
            json!({"slug": "alfa", "enabled": true}),
        );
        assert!(tmp.join(".claude/skills/alfa/scripts/run.sh").exists());
        assert!(
            !tmp.join(".claude/skills/alfa/.unison-source.json").exists(),
            "i metadati non finiscono nei provider"
        );
        let files = call("/api/skill/files", json!({"slug": "alfa"}));
        assert_eq!(files.as_array().unwrap().len(), 2);
        assert!(call(
            "/api/skill/file",
            json!({"slug": "alfa", "path": "scripts/run.sh"})
        )["content"]
            .as_str()
            .unwrap()
            .contains("ciao"));
        call(
            "/api/skill/file/save",
            json!({"slug": "alfa", "path": "scripts/run.sh", "content": "#!/bin/sh\necho modificato\n"}),
        );
        assert!(
            fs::read_to_string(tmp.join(".claude/skills/alfa/scripts/run.sh"))
                .unwrap()
                .contains("modificato"),
            "propagata"
        );
        call(
            "/api/skill/file/save",
            json!({"slug": "alfa", "path": "note/leggimi.md", "content": "ciao"}),
        );
        assert!(tmp.join(".claude/skills/alfa/note/leggimi.md").exists());
        for bad in ["../x", "/etc/passwd", ".unison", "a/../b", "SKILL.md"] {
            assert!(
                api(
                    "/api/skill/file/save",
                    json!({"slug": "alfa", "path": bad, "content": "x"})
                )
                .is_err(),
                "{bad}"
            );
        }
        let st = call("/api/state", Value::Null);
        assert!(
            st["skills"]
                .as_array()
                .unwrap()
                .iter()
                .find(|x| x["slug"] == "alfa")
                .unwrap()["modified"]
                == true
        );
        // upstream cambia + modifiche locali = conflitto
        fs::write(
            repo.join("skills/alfa/SKILL.md"),
            "---\nname: Alfa Originale\ndescription: seconda versione\n---\n\n# Alfa v2\n",
        )
        .unwrap();
        git(&["add", "-A"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "due",
        ]);
        let chk = api("/api/gh/check", json!({"slug": "alfa"})).unwrap();
        assert_eq!(chk["state"], "conflict", "{chk}");
        assert!(
            chk["theirs"].as_str().unwrap().contains("v2")
                && chk["files"].to_string().contains("SKILL.md")
        );
        assert!(api(
            "/api/gh/update",
            json!({"slug": "alfa", "cloneId": chk["cloneId"], "force": false})
        )
        .is_err());
        let r = call(
            "/api/gh/update",
            json!({"slug": "alfa", "cloneId": chk["cloneId"], "force": true}),
        );
        assert!(r["error"].is_null(), "{r}");
        assert!(
            fs::read_to_string(tmp.join(".claude/skills/alfa/SKILL.md"))
                .unwrap()
                .contains("v2"),
            "aggiornata e riallineata ai provider"
        );
        assert!(!tmp.join(".claude/skills/alfa/note/leggimi.md").exists());
        assert!(
            fs::read_dir(tmp.join("Library/Application Support/Unison/backups"))
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with("skill-alfa-")),
            "backup delle modifiche locali"
        );
        assert_eq!(
            api("/api/gh/check", json!({"slug": "alfa"})).unwrap()["state"],
            "same"
        );
        // upstream cambia di nuovo, nessuna modifica locale: aggiornamento semplice
        fs::write(
            repo.join("skills/alfa/SKILL.md"),
            "---\nname: Alfa Originale\ndescription: terza versione\n---\n\n# Alfa v3\n",
        )
        .unwrap();
        git(&["add", "-A"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "tre",
        ]);
        let chk = api("/api/gh/check", json!({"slug": "alfa"})).unwrap();
        assert_eq!(chk["state"], "update");
        let r = call(
            "/api/gh/update",
            json!({"slug": "alfa", "cloneId": chk["cloneId"], "force": false}),
        );
        assert!(r["error"].is_null(), "{r}");
        assert!(fs::read_to_string(tmp.join(".claude/skills/alfa/SKILL.md"))
            .unwrap()
            .contains("v3"));
        assert!(
            api("/api/gh/check", json!({"slug": "demo"})).is_err(),
            "demo non viene da GitHub"
        );
        // ---- impostazioni + backup su Git (remoto finto in locale) ----
        for bad in [
            "-oProxyCommand=x",
            "ext::sh -c x",
            "file:///etc/passwd",
            "https://tok@github.com/a/b.git",
            "ftp://h/x",
            "",
        ] {
            assert!(valid_remote(bad).is_err(), "{bad}");
        }
        for good in [
            "git@github.com:a/b.git",
            "https://github.com/a/b.git",
            "ssh://git@host:22/a/b.git",
        ] {
            assert!(valid_remote(good).is_ok(), "{good}");
        }
        assert!(
            api("/api/git/connect", json!({"url": "-x"})).is_err()
                && api("/api/git/connect", json!({"url": "/tmp/locale"})).is_err()
        );
        assert!(
            valid_branch("main").is_ok()
                && valid_branch("--x").is_err()
                && valid_branch("a..b").is_err()
        );
        let r = call("/api/settings/save", json!({"theme": "dark"}));
        assert_eq!(r["settings"]["theme"], "dark");
        assert!(api("/api/settings/save", json!({"theme": "rosa"})).is_err());
        assert!(
            api("/api/git/now", json!({})).is_err(),
            "senza repository collegato"
        );

        let remote = tmp.join("remote.git");
        let url = remote.to_str().unwrap().to_string();
        run_git(&["init", "-q", "--bare", "-b", "main", &url], None, 30).unwrap();
        let rg = |a: &[&str]| {
            let mut v = vec!["--git-dir", url.as_str()];
            v.extend_from_slice(a);
            run_git(&v, None, 30).unwrap()
        };
        let wait_idle = || {
            for _ in 0..100 {
                if gst(|g| g.inflight) == 0 {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            panic!("push non terminato");
        };
        let r = git_connect(&url, "main", "auto").unwrap();
        assert_eq!(r["needsChoice"], false);
        let files = rg(&["ls-tree", "-r", "--name-only", "main"]);
        assert!(
            files.contains("skills/alfa/SKILL.md")
                && files.contains("prompts.json")
                && files.contains("state.json")
                && files.contains(".gitignore"),
            "{files}"
        );
        assert!(
            !files.contains("backups")
                && !files.contains("settings.json")
                && !files.contains("tmp/"),
            "{files}"
        );
        assert_eq!(call("/api/state", Value::Null)["git"]["connected"], true);
        // ogni modifica = commit + push
        let n0: u32 = rg(&["rev-list", "--count", "main"]).parse().unwrap();
        call("/api/prompt", json!({"name": "ProvaGit", "text": "uno"}));
        wait_idle();
        let n1: u32 = rg(&["rev-list", "--count", "main"]).parse().unwrap();
        assert_eq!(n1, n0 + 1, "un commit per modifica");
        assert!(rg(&["log", "-1", "--format=%s", "main"]).starts_with("Save prompt"));
        assert!(call("/api/state", Value::Null)["git"]["error"].is_null());
        // un altro Mac pubblica una skill: la scarichiamo
        let other = tmp.join("other");
        run_git(&["clone", "-q", &url, other.to_str().unwrap()], None, 30).unwrap();
        let og = |a: &[&str]| run_git(a, Some(&other), 30).unwrap();
        og(&["config", "user.email", "o@o"]);
        og(&["config", "user.name", "o"]);
        fs::create_dir_all(other.join("skills/zeta")).unwrap();
        fs::write(
            other.join("skills/zeta/SKILL.md"),
            "---\nname: zeta\ndescription: da altro mac\n---\n",
        )
        .unwrap();
        og(&["add", "-A"]);
        og(&["commit", "-q", "-m", "zeta"]);
        og(&["push", "-q", "origin", "main"]);
        let r = call("/api/git/pull", json!({}));
        assert!(r["error"].is_null(), "{r}");
        assert!(
            skills_dir().join("zeta/SKILL.md").exists(),
            "scaricata dal remoto"
        );
        // divergenza: il remoto avanza e anche il locale
        fs::write(other.join("skills/zeta/extra.md"), "x").unwrap();
        og(&["add", "-A"]);
        og(&["commit", "-q", "-m", "extra"]);
        og(&["push", "-q", "origin", "main"]);
        call("/api/prompt", json!({"name": "SoloLocale", "text": "due"}));
        wait_idle();
        let err = call("/api/state", Value::Null)["git"]["error"]
            .as_str()
            .unwrap_or("")
            .to_string();
        assert!(
            err.contains("Il remoto contiene"),
            "errore comprensibile: {err}"
        );
        assert!(
            api("/api/git/pull", json!({})).is_err(),
            "non si fonde da solo"
        );
        // scelta: sostituisci il locale (con backup)
        let r = call("/api/git/replace-local", json!({}));
        assert!(r["error"].is_null(), "{r}");
        assert!(skills_dir().join("zeta/extra.md").exists());
        assert!(
            !r["prompts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["name"] == "SoloLocale"),
            "prompt locale sostituito"
        );
        assert!(
            fs::read_dir(tmp.join("Library/Application Support/Unison/backups"))
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with("pre-git-")),
            "backup prima di sostituire"
        );
        // scelta: sovrascrivi il remoto
        call("/api/prompt", json!({"name": "ForzaLocale", "text": "tre"}));
        wait_idle();
        og(&["pull", "-q", "origin", "main"]);
        fs::write(other.join("skills/zeta/altro.md"), "y").unwrap();
        og(&["add", "-A"]);
        og(&["commit", "-q", "-m", "altro"]);
        og(&["push", "-q", "origin", "main"]);
        call("/api/prompt", json!({"name": "Ancora", "text": "quattro"}));
        wait_idle();
        let r = call("/api/git/force-push", json!({}));
        assert!(r["error"].is_null(), "{r}");
        assert_eq!(
            rg(&["rev-parse", "main"]),
            super::git(&["rev-parse", "HEAD"]).unwrap(),
            "remoto = locale"
        );
        assert!(call("/api/state", Value::Null)["git"]["error"].is_null());
        // primo collegamento con dati da entrambe le parti: serve una scelta
        let remote2 = tmp.join("remote2.git");
        run_git(
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                remote2.to_str().unwrap(),
            ],
            None,
            30,
        )
        .unwrap();
        og(&["push", "-q", remote2.to_str().unwrap(), "main"]);
        let r = git_connect(remote2.to_str().unwrap(), "main", "auto").unwrap();
        assert_eq!(r["needsChoice"], true);
        assert!(
            load_settings().git_url == url,
            "nessuna modifica senza scelta"
        );
        // scollega: niente più commit
        git_connect(&url, "main", "auto").unwrap();
        call("/api/git/disconnect", json!({}));
        let c0 = super::git(&["rev-list", "--count", "HEAD"]).unwrap();
        call("/api/prompt", json!({"name": "DopoScollego", "text": "x"}));
        assert_eq!(super::git(&["rev-list", "--count", "HEAD"]).unwrap(), c0);
        assert_eq!(call("/api/state", Value::Null)["git"]["connected"], false);
        // utilità
        let info = api("/api/settings/info", json!({})).unwrap();
        assert!(info["backupsCount"].as_u64().unwrap() >= 1 && info["version"].is_string());
        assert_eq!(
            api("/api/backups/clean", json!({"days": 365})).unwrap()["deleted"],
            0
        );
        assert!(api("/api/open", json!({"what": "../etc"})).is_err());
        // headroom: riduzione di health/stats
        let h = json!({"status": "healthy", "uptime_seconds": 5, "config": {"mode": "cache"}});
        let st = json!({"summary": {"api_requests": 3, "compression": {"requests_compressed": 2, "avg_compression_pct": 1.5}},
            "persistent_savings": {"lifetime": {"tokens_saved": 99}}});
        let v = headroom::view(None, None, Some(&h), Some(&st));
        assert_eq!(v["installed"], false);
        assert_eq!(v["running"], true);
        assert_eq!(v["stats"]["lifetimeTokensSaved"], 99);
        assert_eq!(v["stats"]["strategies"], json!([]));
        let h = headroom::series(
            &json!({"series": {"daily": [{"timestamp": "2026-01-01T00:00:00Z", "tokens_saved": 5, "total_input_tokens_delta": 9}]}}),
        );
        assert!(h["daily"][0]["input"] == 9 && h["hourly"] == json!([]));
        assert_eq!(headroom::view(None, None, None, None)["running"], false);
        let _ = fs::remove_dir_all(&tmp);
    }
}
