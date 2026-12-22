//! Comandi, subagent e server MCP. Un file (o una voce di configurazione) non può portare un
//! marcatore: la proprietà si registra in local.json con l'impronta di ciò che Unison ha scritto.
use super::*;
use serde_json::Map;
use toml_edit::{DocumentMut, Item, Table};

pub(super) const MCP_FILE: &str = "mcp.json";
/// Valori di env e header: solo su questo Mac, mai nel backup su Git.
pub(super) const SECRETS_FILE: &str = "mcp-secrets.json";
const KINDS: [&str; 3] = ["command", "agent", "mcp"];

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
pub(super) struct Activation {
    enabled: bool,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    overrides: BTreeMap<String, bool>,
}

/// Server MCP senza segreti: di env e header si salvano solo i nomi.
#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
struct Server {
    transport: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    command: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    args: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    url: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    env: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    headers: Vec<String>,
}
type Servers = BTreeMap<String, Server>;
/// server -> nome della variabile o dell'header -> valore
type Secrets = BTreeMap<String, BTreeMap<String, String>>;

impl Server {
    fn is_http(&self) -> bool {
        self.transport == "http"
    }
    fn keys(&self) -> &[String] {
        if self.is_http() {
            &self.headers
        } else {
            &self.env
        }
    }
}

pub(super) fn store_valid(name: &str, text: &str) -> bool {
    match name {
        MCP_FILE => serde_json::from_str::<Servers>(text).is_ok(),
        _ => serde_json::from_str::<Secrets>(text).is_ok(),
    }
}
fn load<T: serde::de::DeserializeOwned + Default>(file: &str) -> T {
    read(&data_dir().join(file))
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}
fn save<T: Serialize>(file: &str, v: &T, mode: Option<u32>) -> Result<(), String> {
    write_mode(
        &data_dir().join(file),
        serde_json::to_string_pretty(v).unwrap(),
        mode,
    )
}
fn save_secrets(v: &Secrets) -> Result<(), String> {
    save(SECRETS_FILE, v, Some(0o600))
}

// ---------- dove vive ogni tipo ----------
fn archive_dir(kind: &str) -> PathBuf {
    data_dir().join(if kind == "command" {
        "commands"
    } else {
        "agents"
    })
}
fn archive_file(kind: &str, slug: &str) -> PathBuf {
    archive_dir(kind).join(format!("{slug}.md"))
}
/// (cartella, estensione) dei file di comandi e subagent; None = il provider non li prevede.
fn doc_dir(kind: &str, tid: &str) -> Option<(PathBuf, &'static str)> {
    let (dir, ext) = match (kind, tid) {
        ("command", "claudeAgent") => (".claude/commands", "md"),
        ("command", "opencode") => (".config/opencode/commands", "md"),
        ("command", "codex") => (".codex/prompts", "md"),
        ("agent", "claudeAgent") => (".claude/agents", "md"),
        ("agent", "antigravity") => (".gemini/config/agents", "md"),
        ("agent", "opencode") => (".config/opencode/agents", "md"),
        ("agent", "codex") => (".codex/agents", "toml"),
        _ => return None,
    };
    Some((home().join(dir), ext))
}
fn supports(kind: &str, tid: &str) -> bool {
    kind == "mcp" || doc_dir(kind, tid).is_some()
}
fn mcp_config(tid: &str) -> PathBuf {
    match tid {
        "claudeAgent" => home().join(".claude.json"),
        "antigravity" => home().join(".gemini/config/mcp_config.json"),
        "opencode" => opencode_cfg(),
        _ => codex_cfg(),
    }
}
/// File che un backup può sovrascrivere.
pub(super) fn is_managed_file(p: &Path) -> bool {
    PROVIDERS.iter().any(|(tid, _, _, prompt)| {
        p == home().join(prompt)
            || p == mcp_config(tid)
            || ["command", "agent"]
                .iter()
                .any(|k| doc_dir(k, tid).is_some_and(|(d, _)| p.parent() == Some(&d)))
    }) || p == claude_settings()
        || p == agy_cfg()
        || ["command", "agent"]
            .iter()
            .any(|k| p.parent() == Some(&archive_dir(k)))
}

fn valid_name(kind: &str, n: &str) -> bool {
    if kind != "mcp" {
        return valid_slug(n);
    }
    !n.is_empty()
        && n.len() <= 64
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}
fn names(kind: &str) -> Vec<String> {
    if kind == "mcp" {
        return load::<Servers>(MCP_FILE).into_keys().collect();
    }
    files_in(&archive_dir(kind), "md")
}
/// Nomi (senza estensione) dei file con quella estensione.
fn files_in(dir: &Path, ext: &str) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .map(|r| {
            r.flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == ext))
                .filter_map(|p| p.file_stem().map(|n| n.to_string_lossy().to_string()))
                .filter(|n| !n.starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

// ---------- comandi e subagent: traduzione nei formati dei provider ----------
fn split_doc(content: &str) -> (BTreeMap<String, String>, &str) {
    let re = Regex::new(r"(?s)^---[ \t]*\r?\n.*?\r?\n---[ \t]*(\r?\n|$)").unwrap();
    match re.find(content) {
        Some(m) => (
            frontmatter(content).unwrap_or_default(),
            content[m.end()..].trim_start_matches(['\r', '\n']),
        ),
        None => (BTreeMap::new(), content),
    }
}
/// L'archivio usa il formato di Claude Code. Agli altri vanno solo i campi portabili:
/// strumenti e modelli hanno nomi diversi ovunque.
fn render_doc(kind: &str, tid: &str, slug: &str, content: &str) -> String {
    if tid == "claudeAgent" {
        return content.to_string();
    }
    let (fm, body) = split_doc(content);
    let quoted = |v: &str| serde_json::to_string(v).unwrap();
    let description = fm.get("description").map(|d| quoted(d));
    if (kind, tid) == ("agent", "codex") {
        return format!(
            "name = {}\ndescription = {}\ndeveloper_instructions = {}\n",
            quoted(slug),
            description.unwrap_or_else(|| quoted("")),
            quoted(body.trim())
        );
    }
    let mut head = vec![];
    if (kind, tid) == ("agent", "antigravity") {
        head.push(format!("name: {slug}"));
    }
    if let Some(d) = description {
        head.push(format!("description: {d}"));
    }
    if (kind, tid) == ("agent", "opencode") {
        head.push("mode: subagent".into());
    }
    if let (true, Some(h)) = (tid == "codex", fm.get("argument-hint")) {
        head.push(format!("argument-hint: {}", quoted(h)));
    }
    if head.is_empty() {
        return body.to_string();
    }
    format!("---\n{}\n---\n\n{}", head.join("\n"), body)
}
fn normalize_doc(kind: &str, slug: &str, content: &str) -> Result<String, String> {
    if content.trim().is_empty() {
        return Err("Il contenuto è vuoto".into());
    }
    if kind == "command" {
        return Ok(content.to_string());
    }
    norm_skill(slug, content).map_err(|_| {
        "Il subagent deve iniziare con un frontmatter che contiene 'description'".into()
    })
}
/// Da file del provider a formato archivio.
fn doc_from_provider(kind: &str, tid: &str, slug: &str, text: &str) -> Result<String, String> {
    if (kind, tid) != ("agent", "codex") {
        return normalize_doc(kind, slug, text);
    }
    let doc: DocumentMut = text
        .parse()
        .map_err(|_| "TOML non valido: modificalo a mano".to_string())?;
    let field = |k: &str| doc.get(k).and_then(|v| v.as_str()).unwrap_or_default();
    let md = format!(
        "---\nname: {slug}\ndescription: {}\n---\n\n{}\n",
        serde_json::to_string(field("description")).unwrap(),
        field("developer_instructions")
    );
    normalize_doc(kind, slug, &md)
}

// ---------- server MCP: traduzione nei formati dei provider ----------
fn string_map(v: &Value) -> BTreeMap<String, String> {
    v.as_object()
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .collect()
        })
        .unwrap_or_default()
}
fn render_server(tid: &str, d: &Server, values: &BTreeMap<String, String>) -> Value {
    let vars: Map<String, Value> = d
        .keys()
        .iter()
        .filter_map(|k| Some((k.clone(), json!(values.get(k)?))))
        .collect();
    let mut o = Map::new();
    match (tid, d.is_http()) {
        ("claudeAgent", http) => {
            o.insert("type".into(), json!(if http { "http" } else { "stdio" }));
        }
        ("opencode", http) => {
            o.insert("type".into(), json!(if http { "remote" } else { "local" }));
        }
        _ => {}
    }
    if d.is_http() {
        let url = if tid == "antigravity" {
            "serverUrl"
        } else {
            "url"
        };
        o.insert(url.into(), json!(d.url));
    } else if tid == "opencode" {
        let mut cmd = vec![d.command.clone()];
        cmd.extend(d.args.clone());
        o.insert("command".into(), json!(cmd));
    } else {
        o.insert("command".into(), json!(d.command));
        if !d.args.is_empty() {
            o.insert("args".into(), json!(d.args));
        }
    }
    if !vars.is_empty() {
        o.insert(vars_key(tid, d.is_http()).into(), Value::Object(vars));
    }
    Value::Object(o)
}
fn vars_key(tid: &str, http: bool) -> &'static str {
    match (tid, http) {
        ("codex", true) => "http_headers",
        (_, true) => "headers",
        ("opencode", false) => "environment",
        _ => "env",
    }
}
/// (server, valori, opzioni che Unison non sa trasportare)
type Parsed = (Server, BTreeMap<String, String>, Vec<String>);
fn parse_server(tid: &str, v: &Value) -> Result<Parsed, String> {
    let o = v.as_object().ok_or("Voce MCP non riconosciuta")?;
    let url = v["url"].as_str().or(v["serverUrl"].as_str());
    if v["type"] == "sse" {
        return Err("Trasporto SSE non supportato: usa HTTP o un comando locale".into());
    }
    let strings = |v: &Value| -> Vec<String> {
        v.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut d = Server::default();
    if let Some(u) = url {
        d.transport = "http".into();
        d.url = u.into();
    } else {
        d.transport = "stdio".into();
        let mut cmd = match &v["command"] {
            Value::String(c) => vec![c.clone()],
            c => strings(c),
        };
        cmd.extend(strings(&v["args"]));
        if cmd.is_empty() {
            return Err("Voce MCP non riconosciuta".into());
        }
        d.command = cmd.remove(0);
        d.args = cmd;
    }
    let vk = vars_key(tid, d.is_http());
    let values = string_map(&v[vk]);
    let keys: Vec<String> = values.keys().cloned().collect();
    if d.is_http() {
        d.headers = keys;
    } else {
        d.env = keys;
    }
    let known = [
        "type",
        "url",
        "serverUrl",
        "command",
        "args",
        "enabled",
        "disabled",
        vk,
    ];
    let dropped = o
        .keys()
        .filter(|k| !known.contains(&k.as_str()))
        .cloned()
        .collect();
    Ok((d, values, dropped))
}
/// Forma stabile per i confronti: ordina le chiavi e ignora i valori predefiniti che le CLI aggiungono.
fn canonical(v: &Value) -> Value {
    match v {
        Value::Object(o) => {
            let sorted: BTreeMap<&String, Value> = o
                .iter()
                .filter(|(k, v)| {
                    !((*k == "disabled" && **v == json!(false))
                        || (*k == "enabled" && **v == json!(true))
                        || v.as_object().is_some_and(|m| m.is_empty())
                        || v.as_array().is_some_and(|a| a.is_empty()))
                })
                .map(|(k, v)| (k, canonical(v)))
                .collect();
            sorted.into_iter().map(|(k, v)| (k.clone(), v)).collect()
        }
        Value::Array(a) => a.iter().map(canonical).collect(),
        _ => v.clone(),
    }
}

fn toml_to_json(i: &Item) -> Value {
    if let Some(t) = i.as_table_like() {
        return t
            .iter()
            .map(|(k, v)| (k.to_string(), toml_to_json(v)))
            .collect();
    }
    if let Some(a) = i.as_array() {
        return a
            .iter()
            .map(|v| toml_to_json(&Item::Value(v.clone())))
            .collect();
    }
    if let Some(s) = i.as_str() {
        return json!(s);
    }
    if let Some(b) = i.as_bool() {
        return json!(b);
    }
    i.as_integer()
        .map(|n| json!(n))
        .or(i.as_float().map(|n| json!(n)))
        .unwrap_or(Value::Null)
}
fn json_to_toml(v: &Value) -> Item {
    match v {
        Value::Object(o) => {
            let mut t = Table::new();
            for (k, v) in o {
                t.insert(k, json_to_toml(v));
            }
            Item::Table(t)
        }
        Value::Array(a) => {
            let arr: toml_edit::Array = a.iter().filter_map(|x| x.as_str()).collect();
            toml_edit::value(arr)
        }
        _ => toml_edit::value(v.as_str().unwrap_or_default()),
    }
}
fn parse_toml(text: &str) -> Result<DocumentMut, String> {
    text.parse().map_err(|_| {
        format!(
            "{} non è un TOML valido: modificalo a mano",
            codex_cfg().display()
        )
    })
}

/// Tutti i server configurati in un provider, anche non gestiti.
fn entries(tid: &str) -> Result<Map<String, Value>, String> {
    let object = |v: &Value| v.as_object().cloned().unwrap_or_default();
    if tid == "codex" {
        let doc = parse_toml(&read_opt(&codex_cfg())?.unwrap_or_default())?;
        return Ok(doc
            .get("mcp_servers")
            .map(|i| object(&toml_to_json(i)))
            .unwrap_or_default());
    }
    let cfg = load_json_obj(&mcp_config(tid))?;
    if tid != "opencode" {
        return Ok(object(&cfg["mcpServers"]));
    }
    // OpenCode 1 teneva i server direttamente sotto "mcp", la 2 sotto "mcp.servers"
    let mut all = object(&cfg["mcp"]);
    let servers = all.shift_remove("servers").unwrap_or_default();
    all.retain(|_, v| v["type"].is_string());
    all.extend(object(&servers));
    Ok(all)
}
fn set_entry(tid: &str, name: &str, entry: Option<&Value>) -> Result<(), String> {
    let path = mcp_config(tid);
    if tid == "opencode" && path.with_extension("jsonc").exists() {
        return Err("esiste opencode.jsonc (con commenti): modifica i server MCP a mano".into());
    }
    // le CLI riscrivono questi file mentre girano: se cambia sotto mano si riparte dalla versione nuova
    for _ in 0..5 {
        let before = read_opt(&path)?;
        let text = before.clone().unwrap_or_default();
        let new = if tid == "codex" {
            set_toml_entry(&text, name, entry)?
        } else {
            let mut cfg = load_json_obj(&path)?;
            set_json_entry(tid, &mut cfg, name, entry)?;
            format!("{}\n", serde_json::to_string_pretty(&cfg).unwrap())
        };
        backup_file(&path)?;
        if read_opt(&path)? == before {
            // un file nuovo può contenere segreti; uno esistente conserva i suoi permessi
            let mode = before.is_none().then_some(0o600);
            return write_mode(&path, new, mode);
        }
    }
    Err(format!(
        "{} è in uso da un altro programma: riprova",
        path.display()
    ))
}
fn set_json_entry(
    tid: &str,
    cfg: &mut Value,
    name: &str,
    entry: Option<&Value>,
) -> Result<(), String> {
    let unexpected = || "la sezione dei server MCP ha un formato inatteso".to_string();
    let root = cfg.as_object_mut().ok_or_else(unexpected)?;
    let (outer, inner) = if tid == "opencode" {
        ("mcp", Some("servers"))
    } else {
        ("mcpServers", None)
    };
    let mut slot = root.entry(outer).or_insert(json!({}));
    if let Some(k) = inner {
        let o = slot.as_object_mut().ok_or_else(unexpected)?;
        // eventuale voce omonima nel vecchio formato
        if name != k {
            o.shift_remove(name);
        }
        slot = o.entry(k).or_insert(json!({}));
    }
    let servers = slot.as_object_mut().ok_or_else(unexpected)?;
    match entry {
        Some(e) => {
            servers.insert(name.into(), e.clone());
        }
        None => {
            servers.shift_remove(name);
        }
    }
    let empty = servers.is_empty();
    if let (true, Some(k)) = (empty, inner) {
        let o = root[outer].as_object_mut().ok_or_else(unexpected)?;
        o.shift_remove(k);
        if o.is_empty() {
            root.shift_remove(outer);
        }
    }
    Ok(())
}
fn set_toml_entry(text: &str, name: &str, entry: Option<&Value>) -> Result<String, String> {
    // il blocco delle skill spente resta fuori: una tabella aggiunta in coda finirebbe al suo interno
    let (base, block) = match toml_block(text) {
        Some((a, b)) => (
            format!("{}{}", &text[..a], text[b..].trim_start_matches('\n')),
            Some(&text[a..b]),
        ),
        None => (text.to_string(), None),
    };
    let mut doc = parse_toml(&base)?;
    let slot = doc.entry("mcp_servers").or_insert_with(|| {
        let mut t = Table::new();
        t.set_implicit(true);
        Item::Table(t)
    });
    let servers = slot
        .as_table_like_mut()
        .ok_or("la sezione dei server MCP ha un formato inatteso")?;
    match entry {
        Some(e) => {
            servers.insert(name, json_to_toml(e));
        }
        None => {
            servers.remove(name);
        }
    }
    if servers.is_empty() {
        doc.remove("mcp_servers");
    }
    let out = doc.to_string().trim_end().to_string();
    let parts: Vec<&str> = [Some(out.as_str()), block]
        .into_iter()
        .flatten()
        .filter(|p| !p.is_empty())
        .collect();
    Ok(format!("{}\n", parts.join("\n\n")))
}

// ---------- confronto e allineamento ----------
/// Contenuti presenti in un provider, letti una volta sola per piano.
struct Present {
    tid: &'static str,
    servers: Result<Map<String, Value>, String>,
}
impl Present {
    fn new(tid: &'static str) -> Self {
        Present {
            tid,
            servers: entries(tid),
        }
    }
    fn get(&self, kind: &str, slug: &str) -> Result<Option<String>, String> {
        if kind == "mcp" {
            let all = self.servers.as_ref().map_err(|e| e.clone())?;
            return Ok(all.get(slug).map(|v| canonical(v).to_string()));
        }
        match doc_dir(kind, self.tid) {
            Some((d, ext)) => read_opt(&d.join(format!("{slug}.{ext}"))),
            None => Ok(None),
        }
    }
}
/// Contenuto da scrivere; None se su questo Mac mancano dei valori riservati.
fn desired(kind: &str, tid: &str, slug: &str) -> Option<String> {
    if kind != "mcp" {
        return read(&archive_file(kind, slug)).map(|c| render_doc(kind, tid, slug, &c));
    }
    let d = load::<Servers>(MCP_FILE).remove(slug)?;
    let values = load::<Secrets>(SECRETS_FILE)
        .remove(slug)
        .unwrap_or_default();
    d.keys()
        .iter()
        .all(|k| values.contains_key(k))
        .then(|| canonical(&render_server(tid, &d, &values)).to_string())
}
fn put(kind: &str, tid: &str, slug: &str, content: Option<&str>) -> Result<(), String> {
    if kind == "mcp" {
        let v: Option<Value> = content.and_then(|c| serde_json::from_str(c).ok());
        return set_entry(tid, slug, v.as_ref());
    }
    let (dir, ext) = doc_dir(kind, tid).ok_or("Provider sconosciuto")?;
    let p = dir.join(format!("{slug}.{ext}"));
    match content {
        Some(c) => write(&p, c),
        None => fs::remove_file(&p).map_err(|e| e.to_string()),
    }
}
fn fingerprint(t: &str) -> String {
    format!("{:x}", Sha256::digest(t.as_bytes()))
}
fn effective(s: &State, kind: &str, tid: &str, slug: &str) -> bool {
    s.items
        .get(kind)
        .and_then(|m| m.get(slug))
        .is_some_and(|a| a.overrides.get(tid).copied().unwrap_or(a.enabled))
}

/// Riattiva ciò che risulta già scritto nei provider.
pub(super) fn enable_deployed(st: &mut State) {
    for key in st.local.deployed.values().flat_map(|m| m.keys()) {
        if let Some((kind, slug)) = key.split_once('/') {
            let items = st.items.entry(kind.into()).or_default();
            items.entry(slug.into()).or_default().enabled = true;
        }
    }
}

pub(super) fn plan(s: &State, act: &BTreeMap<String, bool>) -> Vec<Value> {
    let none = BTreeMap::new();
    let mut out = vec![];
    for (tid, ..) in PROVIDERS {
        let present = Present::new(tid);
        let owned = s.local.deployed.get(tid).unwrap_or(&none);
        for kind in KINDS.into_iter().filter(|k| supports(k, tid)) {
            let mut push = |slug: &str, state: &str, detail: Option<String>| {
                out.push(json!({"target": tid, "kind": kind, "slug": slug, "state": state, "detail": detail}));
            };
            let wanted: Vec<String> = names(kind)
                .into_iter()
                .filter(|n| act[tid] && effective(s, kind, tid, n))
                .collect();
            for slug in &wanted {
                let cur = match present.get(kind, slug) {
                    Ok(c) => c,
                    Err(e) => {
                        push(slug, "error", Some(e));
                        continue;
                    }
                };
                let mark = owned.get(&format!("{kind}/{slug}"));
                let state = match (desired(kind, tid, slug), cur) {
                    (None, _) => "values",
                    (Some(_), None) => "missing",
                    (Some(d), Some(c)) if d == c => "ok",
                    (Some(_), Some(c)) => match mark {
                        Some(m) if *m == fingerprint(&c) => "outdated",
                        Some(_) => "modified",
                        None => "conflict",
                    },
                };
                push(slug, state, None);
            }
            let prefix = format!("{kind}/");
            for slug in owned.keys().filter_map(|k| k.strip_prefix(&prefix)) {
                if wanted.iter().any(|w| w == slug) {
                    continue;
                }
                match present.get(kind, slug) {
                    Ok(None) => {}
                    Ok(Some(_)) => push(slug, "orphan", None),
                    Err(e) => push(slug, "error", Some(e)),
                }
            }
        }
    }
    out
}

pub(super) fn sync(
    s: &State,
    plan: &[Value],
    force: &Force,
    focus: Option<&str>,
) -> (usize, Vec<String>) {
    let mut deployed = s.local.deployed.clone();
    let (mut changed, mut skipped) = (0, vec![]);
    for e in plan {
        let (kind, slug, state) = (s_(e, "kind"), s_(e, "slug"), s_(e, "state"));
        if !KINDS.contains(&kind) {
            continue;
        }
        let Some((tid, label, ..)) = PROVIDERS.iter().find(|p| p.0 == e["target"]) else {
            continue;
        };
        let key = format!("{kind}/{slug}");
        let mine = deployed.entry(tid.to_string()).or_default();
        let forced = force
            .iter()
            .any(|(t, k, n)| t == tid && k == kind && n == slug);
        let loud = focus.is_none_or(|f| f == slug);
        let mut warn = |m: String| {
            if loud {
                skipped.push(m)
            }
        };
        let res: Result<(), String> = (|| {
            match state {
                "ok" => {
                    if let Some(d) = desired(kind, tid, slug) {
                        mine.insert(key, fingerprint(&d));
                    }
                }
                "conflict" if !forced => warn(format!(
                    "{label}: «{slug}» esiste già e non è gestito da Unison"
                )),
                "modified" if !forced => warn(format!(
                    "{label}: «{slug}» è stata modificata nel provider: scegli quale versione tenere"
                )),
                "values" => warn(format!(
                    "{label}: a «{slug}» mancano dei valori riservati su questo Mac"
                )),
                "error" => warn(format!("{label}: {}", s_(e, "detail"))),
                "missing" | "outdated" | "modified" | "conflict" => {
                    let d = desired(kind, tid, slug).ok_or("Elemento inesistente")?;
                    if state != "missing" && kind != "mcp" {
                        backup_doc(kind, tid, slug)?;
                    }
                    put(kind, tid, slug, Some(&d))?;
                    mine.insert(key, fingerprint(&d));
                    changed += 1;
                }
                "orphan" => {
                    if kind != "mcp" {
                        backup_doc(kind, tid, slug)?;
                    }
                    put(kind, tid, slug, None)?;
                    mine.remove(&key);
                    changed += 1;
                }
                _ => {}
            }
            Ok(())
        })();
        if let Err(m) = res {
            skipped.push(format!("{label}: {m}"));
        }
    }
    // impronte di cose che non ci sono più, né in archivio né nel provider
    for (tid, mine) in deployed.iter_mut() {
        mine.retain(|k, _| {
            plan.iter().any(|e| {
                e["target"] == tid.as_str() && *k == format!("{}/{}", s_(e, "kind"), s_(e, "slug"))
            })
        });
    }
    if deployed != s.local.deployed {
        let mut l = load_state().local;
        l.deployed = deployed;
        if let Err(e) = save_local(&l) {
            skipped.push(e);
        }
    }
    (changed, skipped)
}
fn s_<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}
fn backup_doc(kind: &str, tid: &str, slug: &str) -> Result<(), String> {
    match doc_dir(kind, tid) {
        Some((d, ext)) => backup_file(&d.join(format!("{slug}.{ext}"))),
        None => Ok(()),
    }
}

// ---------- viste ----------
pub(super) fn view(s: &State, act: &BTreeMap<String, bool>) -> Value {
    let (servers, secrets) = (load::<Servers>(MCP_FILE), load::<Secrets>(SECRETS_FILE));
    let mut out = Map::new();
    for kind in KINDS {
        let list: Vec<Value> = names(kind)
            .iter()
            .map(|slug| {
                let a = s
                    .items
                    .get(kind)
                    .and_then(|m| m.get(slug))
                    .cloned()
                    .unwrap_or_default();
                let mut v = json!({"slug": slug, "enabled": a.enabled, "overrides": a.overrides});
                if let Some(d) = servers.get(slug).filter(|_| kind == "mcp") {
                    // i valori non escono mai dal backend: si dice solo se ci sono
                    let vars: Vec<Value> = d
                        .keys()
                        .iter()
                        .map(|k| json!({"key": k, "set": secrets.get(slug).is_some_and(|m| m.contains_key(k))}))
                        .collect();
                    v["description"] = json!(detail(&render_server("claudeAgent", d, &BTreeMap::new())));
                    v["server"] = json!({"transport": d.transport, "command": d.command, "args": d.args, "url": d.url, "vars": vars});
                } else {
                    let c = read(&archive_file(kind, slug)).unwrap_or_default();
                    let (fm, body) = split_doc(&c);
                    v["description"] = json!(fm.get("description").cloned().unwrap_or_else(|| body
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_string()));
                    v["claudeOnly"] = fm
                        .keys()
                        .filter(|k| !["name", "description", "argument-hint"].contains(&k.as_str()))
                        .map(|k| json!(k))
                        .collect();
                    v["content"] = json!(c);
                }
                v
            })
            .collect();
        let targets: Vec<&str> = PROVIDERS
            .iter()
            .map(|p| p.0)
            .filter(|t| act[*t] && supports(kind, t))
            .collect();
        out.insert(kind.into(), json!({"list": list, "targets": targets}));
    }
    Value::Object(out)
}
/// Comando o indirizzo, in una riga.
fn detail(v: &Value) -> String {
    parse_server("", v)
        .map(|(d, ..)| {
            if d.is_http() {
                d.url
            } else {
                format!("{} {}", d.command, d.args.join(" "))
                    .trim()
                    .to_string()
            }
        })
        .unwrap_or_default()
}
fn is_owned(s: &State, tid: &str, kind: &str, slug: &str) -> bool {
    s.local
        .deployed
        .get(tid)
        .is_some_and(|m| m.contains_key(&format!("{kind}/{slug}")))
}
pub(super) fn provider_mcp(s: &State, tid: &str) -> Vec<Value> {
    let source = mcp_config(tid);
    let source = source.strip_prefix(home()).unwrap_or(&source);
    entries(tid)
        .unwrap_or_default()
        .iter()
        .map(|(name, v)| json!({"name": name, "source": format!("~/{}", source.display()), "detail": detail(v), "managed": is_owned(s, tid, "mcp", name)}))
        .collect()
}
pub(super) fn provider_docs(s: &State, tid: &str) -> Vec<Value> {
    let mut out = vec![];
    for kind in ["command", "agent"] {
        let Some((dir, ext)) = doc_dir(kind, tid) else {
            continue;
        };
        for slug in files_in(&dir, ext) {
            let path = remember(&dir.join(format!("{slug}.{ext}")));
            out.push(json!({"kind": kind, "slug": slug, "path": path, "managed": is_owned(s, tid, kind, &slug)}));
        }
    }
    out
}
pub(super) fn diff(
    s: &State,
    tid: &str,
    kind: &str,
    slug: &str,
    on: bool,
) -> Result<Value, String> {
    if !KINDS.contains(&kind) || !valid_name(kind, slug) {
        return Err("Nome non valido".into());
    }
    let tid = PROVIDERS
        .iter()
        .find(|p| p.0 == tid)
        .ok_or("Provider sconosciuto")?
        .0;
    let before = Present::new(tid).get(kind, slug)?;
    let after = desired(kind, tid, slug).filter(|_| on && effective(s, kind, tid, slug));
    let (before, after) = (before.unwrap_or_default(), after.unwrap_or_default());
    let (before, after) = if kind == "mcp" {
        masked(tid, &before, &after)
    } else {
        (before, after)
    };
    Ok(json!([{"path": slug, "before": before, "after": after}]))
}
/// Versione leggibile di due voci MCP, con i valori riservati nascosti (ma segnalati se diversi).
fn masked(tid: &str, a: &str, b: &str) -> (String, String) {
    let parse = |t: &str| serde_json::from_str::<Value>(t).unwrap_or(Value::Null);
    let (va, vb) = (parse(a), parse(b));
    let show = |v: &Value, other: &Value, side: &str| {
        let mut v = v.clone();
        for k in [vars_key(tid, true), vars_key(tid, false)] {
            let Some(vars) = v.get_mut(k).and_then(|x| x.as_object_mut()) else {
                continue;
            };
            for (name, value) in vars.iter_mut() {
                let same = other[k][name.as_str()] == *value;
                *value = json!(if same {
                    "••••".to_string()
                } else {
                    format!("•••• ({side})")
                });
            }
        }
        if v.is_null() {
            String::new()
        } else {
            serde_json::to_string_pretty(&v).unwrap()
        }
    };
    (show(&va, &vb, "provider"), show(&vb, &va, "Unison"))
}

// ---------- API ----------
/// Some = risposta immediata; None = modifica fatta, si prosegue con il sync.
pub(super) fn api(path: &str, body: &Value, st: &mut State) -> Result<Option<Value>, String> {
    let (kind, slug, tid) = (
        s_(body, "kind"),
        s_(body, "slug").trim(),
        s_(body, "target"),
    );
    if !KINDS.contains(&kind) {
        return Err("operazione sconosciuta".into());
    }
    if path == "/api/item/candidates" {
        return Ok(Some(candidates(st, kind)));
    }
    if !valid_name(kind, slug) {
        return Err("Nome non valido: usa minuscole, numeri, - e _ (max 64)".into());
    }
    let exists = names(kind).iter().any(|n| n == slug);
    let creating = body["isNew"] == true || path == "/api/item/import";
    if exists && creating {
        return Err("In archivio esiste già un elemento con questo nome".into());
    }
    if !exists && !creating {
        return Err("Elemento inesistente".into());
    }
    let provider = || PROVIDERS.iter().find(|p| p.0 == tid && supports(kind, tid));
    match path {
        "/api/item/save" if kind == "mcp" => save_server(slug, &body["server"])?,
        "/api/item/save" => write(
            &archive_file(kind, slug),
            normalize_doc(kind, slug, s_(body, "content"))?,
        )?,
        "/api/item/toggle" => {
            let a = st
                .items
                .entry(kind.into())
                .or_default()
                .entry(slug.into())
                .or_default();
            a.enabled = body["enabled"] == true;
            a.overrides.clear();
            save_state(st)?;
        }
        "/api/item/override" => {
            provider().ok_or("Provider sconosciuto")?;
            let a = st
                .items
                .entry(kind.into())
                .or_default()
                .entry(slug.into())
                .or_default();
            let on = body["enabled"] == true;
            if on == a.enabled {
                a.overrides.remove(tid);
            } else {
                a.overrides.insert(tid.into(), on);
            }
            save_state(st)?;
        }
        "/api/item/delete" => {
            if kind == "mcp" {
                let mut all: Servers = load(MCP_FILE);
                all.remove(slug);
                save(MCP_FILE, &all, None)?;
                let mut secrets: Secrets = load(SECRETS_FILE);
                if secrets.remove(slug).is_some() {
                    save_secrets(&secrets)?;
                }
            } else {
                let p = archive_file(kind, slug);
                backup_file(&p)?;
                fs::remove_file(&p).map_err(|e| e.to_string())?;
            }
            if let Some(m) = st.items.get_mut(kind) {
                m.remove(slug);
            }
            save_state(st)?;
        }
        // copia dal provider all'archivio: nuova voce (import) o versione da tenere (adopt)
        "/api/item/import" | "/api/adopt" => {
            let tid = provider().ok_or("Provider sconosciuto")?.0;
            if kind == "mcp" {
                let all = entries(tid)?;
                let entry = all.get(slug).ok_or("Elemento inesistente")?;
                let (d, values, dropped) = parse_server(tid, entry)?;
                if exists && !dropped.is_empty() {
                    return Err(format!(
                        "La versione del provider usa opzioni che Unison non gestisce: {}",
                        dropped.join(", ")
                    ));
                }
                store_server(slug, d, values)?;
            } else {
                let text = Present::new(tid)
                    .get(kind, slug)?
                    .ok_or("Elemento inesistente")?;
                if exists && tid != "claudeAgent" {
                    return Err("La versione di questo provider è una traduzione parziale: modifica l'archivio a mano".into());
                }
                let p = archive_file(kind, slug);
                let doc = doc_from_provider(kind, tid, slug, &text)?;
                backup_file(&p)?;
                write(&p, doc)?;
            }
        }
        _ => return Err("operazione sconosciuta".into()),
    }
    Ok(None)
}
fn store_server(slug: &str, d: Server, values: BTreeMap<String, String>) -> Result<(), String> {
    let mut secrets: Secrets = load(SECRETS_FILE);
    if values.is_empty() {
        secrets.remove(slug);
    } else {
        secrets.insert(slug.into(), values);
    }
    save_secrets(&secrets)?;
    let mut all: Servers = load(MCP_FILE);
    all.insert(slug.into(), d);
    save(MCP_FILE, &all, None)
}
fn save_server(slug: &str, v: &Value) -> Result<(), String> {
    let http = v["transport"] == "http";
    let (command, url) = (s_(v, "command").trim(), s_(v, "url").trim());
    let mut d = Server {
        transport: if http { "http" } else { "stdio" }.into(),
        ..Default::default()
    };
    if http {
        if !Regex::new(r"^https?://[^\s/@]+(/\S*)?$")
            .unwrap()
            .is_match(url)
        {
            return Err("Indirizzo non valido: usa http(s)://… senza credenziali".into());
        }
        d.url = url.into();
    } else {
        if command.is_empty() {
            return Err("Inserisci il comando da avviare".into());
        }
        d.command = command.into();
        d.args = v["args"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
    }
    let key_ok = Regex::new(if http {
        r"^[A-Za-z0-9-]+$"
    } else {
        r"^[A-Za-z_][A-Za-z0-9_]*$"
    })
    .unwrap();
    let old = load::<Secrets>(SECRETS_FILE)
        .remove(slug)
        .unwrap_or_default();
    let (mut keys, mut values) = (vec![], BTreeMap::new());
    for var in v["vars"].as_array().unwrap_or(&vec![]) {
        let key = s_(var, "key").trim().to_string();
        if !key_ok.is_match(&key) || keys.contains(&key) {
            return Err(format!("Nome di variabile o header non valido: «{key}»"));
        }
        // valore vuoto = tieni quello già salvato
        let value = Some(s_(var, "value"))
            .filter(|x| !x.is_empty())
            .or(old.get(&key).map(String::as_str));
        if let Some(x) = value {
            values.insert(key.clone(), x.to_string());
        }
        keys.push(key);
    }
    if http {
        d.headers = keys;
    } else {
        d.env = keys;
    }
    store_server(slug, d, values)
}
fn candidates(s: &State, kind: &str) -> Value {
    let archive = names(kind);
    let mut out = vec![];
    for (tid, label, ..) in PROVIDERS.into_iter().filter(|p| supports(kind, p.0)) {
        let mut push = |slug: &str,
                        description: String,
                        problem: Option<String>,
                        dropped: Vec<String>| {
            if archive.iter().any(|n| n == slug) || is_owned(s, tid, kind, slug) {
                return;
            }
            let problem = problem.or((!valid_name(kind, slug)).then(|| "Nome non valido".into()));
            out.push(json!({"target": tid, "label": label, "slug": slug, "description": description, "problem": problem, "dropped": dropped}));
        };
        if kind == "mcp" {
            for (name, v) in entries(tid).unwrap_or_default() {
                match parse_server(tid, &v) {
                    Ok((.., dropped)) => push(&name, detail(&v), None, dropped),
                    Err(e) => push(&name, detail(&v), Some(e), vec![]),
                }
            }
        } else if let Some((dir, ext)) = doc_dir(kind, tid) {
            for slug in files_in(&dir, ext) {
                let text = read(&dir.join(format!("{slug}.{ext}"))).unwrap_or_default();
                match doc_from_provider(kind, tid, &slug, &text) {
                    Ok(d) => {
                        let description = split_doc(&d).0.remove("description");
                        push(&slug, description.unwrap_or_default(), None, vec![]);
                    }
                    Err(e) => push(&slug, String::new(), Some(e), vec![]),
                }
            }
        }
    }
    Value::Array(out)
}
