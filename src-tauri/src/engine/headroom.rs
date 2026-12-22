//! Plugin esterno Headroom: proxy locale che comprime il contesto.
use super::*;

pub(super) const URL: &str = "http://127.0.0.1:8787";
pub(super) const REPO: &str = "https://github.com/headroomlabs-ai/headroom";

/// Le app GUI hanno un PATH minimo: cerca anche nei percorsi usuali.
fn bin() -> Option<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .map(PathBuf::from)
        .collect();
    dirs.extend(
        [
            format!("{home}/.local/bin"),
            "/opt/homebrew/bin".into(),
            "/usr/local/bin".into(),
        ]
        .map(PathBuf::from),
    );
    dirs.into_iter()
        .map(|d| d.join("headroom"))
        .find(|p| p.is_file())
}

fn get(path: &str) -> Option<Value> {
    let out = Command::new("curl")
        .args(["-s", "-f", "-m", "5", &format!("{URL}{path}")])
        .output()
        .ok()?;
    serde_json::from_slice(&out.stdout).ok()
}

/// Coppie nome/valore positive, dalla più grande.
fn ranked(v: &Value) -> Vec<Value> {
    let mut rows: Vec<(String, u64)> = v
        .as_object()
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_u64().filter(|n| *n > 0)?)))
                .collect()
        })
        .unwrap_or_default();
    rows.sort_by_key(|r| std::cmp::Reverse(r.1));
    rows.into_iter()
        .map(|(k, n)| json!({"name": k, "value": n}))
        .collect()
}

/// Riduce health + stats del proxy ai soli campi mostrati dalla UI.
pub(super) fn view(
    bin: Option<&Path>,
    version: Option<String>,
    health: Option<&Value>,
    stats: Option<&Value>,
) -> Value {
    let running = health.map(|h| h["status"] == "healthy").unwrap_or(false);
    let mut v = json!({
        "installed": bin.is_some(),
        "path": bin.map(|p| p.display().to_string()),
        "version": version,
        "running": running,
        "url": URL,
        "uptime": health.and_then(|h| h["uptime_seconds"].as_f64()),
        "mode": health.and_then(|h| h["config"]["mode"].as_str()),
    });
    if let Some(st) = stats {
        let c = &st["summary"]["compression"];
        let cost = &st["summary"]["cost"];
        let cache = &st["prefix_cache"]["totals"];
        let l = &st["persistent_savings"]["lifetime"];
        let models: serde_json::Map<String, Value> = st["persistent_savings"]["by_model"]
            .as_object()
            .map(|o| {
                o.iter()
                    .filter(|(k, _)| !k.starts_with("passthrough:"))
                    .map(|(k, m)| (k.clone(), m["tokens_saved"].clone()))
                    .collect()
            })
            .unwrap_or_default();
        v["stats"] = json!({
            "requests": st["requests"]["total"],
            "failed": st["requests"]["failed"],
            "rateLimited": st["requests"]["rate_limited"],
            "compressedRequests": c["requests_compressed"],
            "avgPct": c["avg_compression_pct"],
            "bestPct": c["best_compression_pct"],
            "tokensBefore": c["total_tokens_before"],
            "tokensRemoved": c["total_tokens_removed"],
            "tokensOutput": st["tokens"]["output"],
            "costUsd": cost["with_headroom_usd"],
            "savedUsd": cost["total_saved_usd"],
            "cacheDiscountUsd": cost["provider_cache_discount_usd"],
            "cacheRead": cache["cache_read_tokens"],
            "cacheWrite": cache["cache_write_tokens"],
            "cacheUncached": cache["uncached_input_tokens"],
            "cacheHitRate": cache["hit_rate"],
            "cacheBusts": cache["bust_count"],
            "overheadMs": st["overhead"]["average_ms"],
            "ttfbMs": st["ttfb"]["average_ms"],
            "latencyMs": st["latency"]["average_ms"],
            "strategies": ranked(&st["tokens_saved_by_strategy"]),
            "waste": ranked(&st["waste_signals"]),
            "models": ranked(&Value::Object(models)),
            "lifetimeRequests": l["requests"],
            "lifetimeTokensSaved": l["tokens_saved"],
            "lifetimeUsdSaved": l["compression_savings_usd"],
            "lifetimeCacheUsd": l["cache_savings_usd"],
            "cacheReadTokens": l["cache_read_tokens"],
        });
    }
    v
}

/// Serie storiche ridotte: un punto per periodo, in token (i costi storici
/// di Headroom non sono confrontabili tra modelli: per i più recenti manca lo sconto cache).
pub(super) fn series(h: &Value) -> Value {
    let points = |k: &str| -> Value {
        h["series"][k]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|p| {
                        json!({"t": p["timestamp"], "saved": p["tokens_saved"],
                            "input": p["total_input_tokens_delta"], "cache": p["cache_read_tokens_delta"]})
                    })
                    .collect()
            })
            .unwrap_or_else(|| json!([]))
    };
    json!({"hourly": points("hourly"), "daily": points("daily"), "weekly": points("weekly"), "monthly": points("monthly")})
}
pub(super) fn history() -> Result<Value, String> {
    get("/stats-history")
        .map(|h| series(&h))
        .ok_or_else(|| "Storico di Headroom non disponibile".into())
}

pub(super) fn status() -> Value {
    let bin = bin();
    // la versione non cambia a runtime e `--version` è lento (Python): una volta sola
    static VERSION: OnceLock<Option<String>> = OnceLock::new();
    let version = VERSION
        .get_or_init(|| {
            let out = Command::new(bin.as_ref()?).arg("--version").output().ok()?;
            String::from_utf8_lossy(&out.stdout)
                .split_whitespace()
                .last()
                .map(str::to_string)
        })
        .clone();
    let health = get("/health");
    let stats = health.as_ref().and_then(|_| get("/stats"));
    view(bin.as_deref(), version, health.as_ref(), stats.as_ref())
}

pub(super) fn start() -> Result<Value, String> {
    use std::os::unix::process::CommandExt;
    if get("/health").is_some() {
        return Ok(status());
    }
    let bin = bin().ok_or("Headroom non è installato")?;
    // processo separato: il proxy resta attivo anche se Unison viene chiuso
    Command::new(bin)
        .arg("proxy")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| e.to_string())?;
    for _ in 0..40 {
        std::thread::sleep(std::time::Duration::from_millis(500));
        if get("/health").is_some() {
            return Ok(status());
        }
    }
    Err("Il proxy Headroom non risponde dopo l'avvio".into())
}
