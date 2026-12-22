//! Copie di sicurezza: creazione, elenco e ripristino.
use super::*;

/// Cosa contiene un backup e dove va rimesso (percorso relativo alla home).
#[derive(Serialize, Deserialize)]
struct Meta {
    kind: String,
    label: String,
    target: String,
    at: u64,
}

fn meta_path(name: &str) -> PathBuf {
    backups_dir().join(format!(".{name}.meta.json"))
}
fn save_meta(name: &str, kind: &str, label: &str, target: &Path) -> Result<(), String> {
    let target = target
        .strip_prefix(home())
        .map_err(|e| e.to_string())?
        .to_string_lossy()
        .to_string();
    let meta = Meta {
        kind: kind.into(),
        label: label.into(),
        target,
        at: now(),
    };
    write(
        &meta_path(name),
        serde_json::to_string(&meta).map_err(|e| e.to_string())?,
    )
}
fn load_meta(name: &str) -> Option<Meta> {
    read(&meta_path(name)).and_then(|t| serde_json::from_str(&t).ok())
}
fn free_name(base: &str) -> String {
    let mut name = base.to_string();
    let mut n = 2;
    while backups_dir().join(&name).exists() {
        name = format!("{base}-{n}");
        n += 1;
    }
    name
}

/// Copia un file prima di modificarlo. Leggibile solo dall'utente: può contenere segreti.
pub(super) fn backup_file(path: &Path) -> Result<(), String> {
    let cur = match fs::read(path) {
        Ok(c) => c,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{}: {}", path.display(), e)),
    };
    let file = path.file_name().unwrap_or_default().to_string_lossy();
    // il percorso entra nell'impronta: AGENTS.md esiste sia per OpenCode sia per Codex
    let mut h = Sha256::new();
    h.update(path.to_string_lossy().as_bytes());
    h.update(&cur);
    let tag = format!("{:x}", h.finalize());
    let name = format!("{}.{}.bak", file.trim_start_matches('.'), &tag[..10]);
    write_mode(&backups_dir().join(&name), cur, Some(0o600))?;
    save_meta(&name, "file", &file, path)
}

/// Copia completa di una skill; `target` è la cartella in cui il ripristino la rimetterà.
pub(super) fn backup_skill(src: &Path, prefix: &str, target: &Path) -> Result<(), String> {
    let slug = src.file_name().unwrap_or_default().to_string_lossy();
    let name = free_name(&format!("{}-{}-{}", prefix, slug, now()));
    copy_tree(src, &backups_dir().join(&name))?;
    save_meta(&name, "skill", &slug, target)
}

const ARCHIVE_DIRS: [&str; 3] = ["skills", "commands", "agents"];
const ARCHIVE_FILES: [&str; 3] = ["prompts.json", "state.json", "mcp.json"];

pub(super) fn backup_archive(prefix: &str) -> Result<(), String> {
    let name = free_name(&format!("{}-{}", prefix, now()));
    let dst = backups_dir().join(&name);
    fs::create_dir_all(&dst).map_err(|e| e.to_string())?;
    for d in ARCHIVE_DIRS {
        if data_dir().join(d).is_dir() {
            copy_tree(&data_dir().join(d), &dst.join(d))?;
        }
    }
    for f in ARCHIVE_FILES {
        if let Some(c) = read_opt(&data_dir().join(f))? {
            write(&dst.join(f), c)?;
        }
    }
    save_meta(&name, "archive", "", &data_dir())
}

/// Copia ricorsiva completa: file nascosti e collegamenti simbolici inclusi.
pub(super) fn copy_tree(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for e in fs::read_dir(src).map_err(|e| e.to_string())? {
        let e = e.map_err(|e| e.to_string())?;
        let ft = e.file_type().map_err(|e| e.to_string())?;
        let to = dst.join(e.file_name());
        if ft.is_symlink() {
            let link = fs::read_link(e.path()).map_err(|e| e.to_string())?;
            std::os::unix::fs::symlink(link, &to).map_err(|e| e.to_string())?;
        } else if ft.is_dir() {
            copy_tree(&e.path(), &to)?;
        } else if ft.is_file() {
            fs::copy(e.path(), &to).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn entries() -> Vec<(String, PathBuf)> {
    fs::read_dir(backups_dir())
        .map(|r| {
            r.flatten()
                .map(|e| (e.file_name().to_string_lossy().to_string(), e.path()))
                .filter(|(n, _)| !n.starts_with('.'))
                .collect()
        })
        .unwrap_or_default()
}
fn modified_at(p: &Path) -> u64 {
    fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub(super) fn count() -> usize {
    entries().len()
}
pub(super) fn list() -> Value {
    let mut v: Vec<Value> = entries()
        .into_iter()
        .map(|(name, p)| {
            let m = load_meta(&name);
            json!({"name": name, "at": m.as_ref().map(|m| m.at).unwrap_or_else(|| modified_at(&p)),
                "kind": m.as_ref().map(|m| m.kind.clone()), "label": m.as_ref().map(|m| m.label.clone()),
                "target": m.as_ref().map(|m| format!("~/{}", m.target)), "restorable": m.is_some()})
        })
        .collect();
    v.sort_by_key(|b| std::cmp::Reverse(b["at"].as_u64()));
    Value::Array(v)
}
pub(super) fn clean(days: u64) -> Value {
    let limit = now().saturating_sub(days * 86400);
    let mut deleted = 0;
    for (name, p) in entries() {
        let at = load_meta(&name)
            .map(|m| m.at)
            .unwrap_or_else(|| modified_at(&p));
        if at > limit {
            continue;
        }
        let removed = if p.is_dir() {
            fs::remove_dir_all(&p)
        } else {
            fs::remove_file(&p)
        };
        if removed.is_ok() {
            let _ = fs::remove_file(meta_path(&name));
            deleted += 1;
        }
    }
    json!({"deleted": deleted})
}

/// Rimette un backup al suo posto. Ciò che c'è ora viene a sua volta salvato.
pub(super) fn restore(name: &str) -> Result<(), String> {
    if name.is_empty() || name.starts_with('.') || name.contains('/') {
        return Err("Nome non valido".into());
    }
    let src = backups_dir().join(name);
    let meta = load_meta(name)
        .filter(|_| src.exists())
        .ok_or("Questo backup non si può ripristinare da qui: aprilo nel Finder")?;
    let target = home().join(&meta.target);
    let parent = target.parent().unwrap_or(Path::new("")).to_path_buf();
    match meta.kind.as_str() {
        "file" if items::is_managed_file(&target) => {
            let content = fs::read(&src).map_err(|e| e.to_string())?;
            backup_file(&target)?;
            write(&target, content)
        }
        "skill"
            if parent == skills_dir() || PROVIDERS.iter().any(|p| home().join(p.2) == parent) =>
        {
            let source = read_opt(&target.join(SRC_FILE))?;
            if target.exists() {
                backup_skill(&target, "pre-restore", &target)?;
            }
            let tmp = staging(&target)?;
            copy_tree(&src, &tmp)?;
            let _ = fs::remove_file(tmp.join(MARKER));
            if let (true, Some(s)) = (!tmp.join(SRC_FILE).exists(), source) {
                write(&tmp.join(SRC_FILE), s)?;
            }
            swap_in(&tmp, &target)
        }
        "archive" if target == data_dir() => {
            backup_archive("pre-restore")?;
            for d in ARCHIVE_DIRS.iter().filter(|d| src.join(d).is_dir()) {
                let to = data_dir().join(d);
                let tmp = staging(&to)?;
                copy_tree(&src.join(d), &tmp)?;
                swap_in(&tmp, &to)?;
            }
            for f in ARCHIVE_FILES {
                if let Some(c) = read_opt(&src.join(f))? {
                    write(&data_dir().join(f), c)?;
                }
            }
            Ok(())
        }
        _ => Err("Percorso non valido".into()),
    }
}
