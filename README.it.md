# Unison

**Un solo archivio di skill e system prompt, tutte le CLI AI allineate.**

Unison è una piccola app per macOS (Tauri) che mantiene allineati **skill** e **system prompt** dei tuoi strumenti AI da riga di comando: Claude Code, Antigravity, OpenCode e Codex. Tieni un unico archivio, muovi un interruttore, e Unison scrive — o rimuove — i file giusti nelle cartelle di ogni provider.

[English](README.md) · Italiano · [Sito](https://unison.gregoriogalante.com/it/)

## Funzioni

- **Archivio di skill** — crea, modifica ed elimina skill. Attivarne una la distribuisce a tutti i provider collegati; disattivarla la toglie ovunque.
- **System prompt** — ne tieni quanti vuoi, ne attivi uno solo. Unison lo scrive in un blocco gestito di `CLAUDE.md`, `GEMINI.md` e `AGENTS.md` senza toccare il resto del file.
- **Pulsante Sync** — allinea ogni provider all'archivio e mostra prima cosa è diverso.
- **Comandi e subagent** — scritti una volta, tradotti nel formato di ogni strumento (Antigravity non ha comandi personalizzati).
- **Server MCP** — configurati una volta per tutti i provider. I valori di variabili d'ambiente e header restano su questo Mac.
- **Controllo per provider** — vedi le skill realmente visibili a ciascun provider, sovrascrivi la scelta globale, spegni una skill su un solo provider, importa le skill locali nell'archivio o eliminale.
- **Import da GitHub** — incolla un repository (o una sua cartella), scegli le skill, modificale e controlla poi gli aggiornamenti dell'origine. Le modifiche locali non vengono mai sovrascritte senza un backup.
- **Ripristino** — ogni backup fatto da Unison si può rimettere al suo posto dalle Impostazioni.
- **Backup su Git** — salva opzionalmente tutto l'archivio in un repository Git; ogni modifica viene committata e inviata in automatico, così puoi ripristinarlo o usarlo su più Mac.
- **Plugin esterni** — pannello opzionale per [Headroom](https://github.com/headroomlabs-ai/headroom) con stato del proxy e grafici; spento di base.
- **Italiano e inglese**, tema chiaro, scuro o automatico.

## Installazione

Scarica l'ultimo DMG dalla pagina [Releases](https://github.com/gregogalante/unison/releases/latest):

| Mac | File |
| --- | --- |
| Apple silicon (M1 e successivi) | `Unison_<versione>_arm64.dmg` |
| Intel | `Unison_<versione>_x64.dmg` |

Trascina **Unison** in *Applicazioni*.

L'app è firmata "ad hoc" (senza certificato Apple Developer a pagamento), quindi la prima volta macOS Gatekeeper protesta. Fai clic destro sull'app e scegli **Apri**, oppure esegui:

```sh
xattr -dr com.apple.quarantine /Applications/Unison.app
```

## Dove scrive Unison

| Provider | Skill | System prompt |
| --- | --- | --- |
| Claude Code | `~/.claude/skills` | `~/.claude/CLAUDE.md` |
| Antigravity | `~/.gemini/config/skills` | `~/.gemini/GEMINI.md` |
| OpenCode | `~/.agents/skills` | `~/.config/opencode/AGENTS.md` |
| Codex | `~/.agents/skills` | `~/.codex/AGENTS.md` |

| Provider | Comandi | Subagent | Server MCP |
| --- | --- | --- | --- |
| Claude Code | `~/.claude/commands` | `~/.claude/agents` | `~/.claude.json` |
| Antigravity | — | `~/.gemini/config/agents` | `~/.gemini/config/mcp_config.json` |
| OpenCode | `~/.config/opencode/commands` | `~/.config/opencode/agents` | `~/.config/opencode/opencode.json` |
| Codex | `~/.codex/prompts` | `~/.codex/agents` | `~/.codex/config.toml` |

Subagent e comandi sono salvati nel formato di Claude Code. Gli altri strumenti ricevono solo nome, descrizione e testo: `tools` e `model` non sono portabili, quindi un subagent limitato su Claude Code altrove usa gli strumenti predefiniti.

Un provider è considerato presente se la sua cartella di configurazione esiste nella tua home. OpenCode e Codex condividono `~/.agents/skills`: Unison gestisce la sovrapposizione.

## Come funziona

- Le skill distribuite da Unison contengono un file marcatore `.unison`. Unison elimina o sovrascrive solo cartelle con quel marcatore; una tua skill con lo stesso nome viene segnalata come **conflitto** e lasciata intatta finché non decidi.
- Il system prompt sta tra `<!-- UNISON:BEGIN … -->` e `<!-- UNISON:END -->` all'inizio di ogni file di prompt.
- Una copia modificata dentro un provider non viene mai sovrascritta in silenzio: Unison mostra le differenze e ti fa scegliere quale versione tenere.
- Comandi, subagent e voci MCP non possono avere un marcatore: Unison registra l'impronta di ciò che ha scritto e lascia stare tutto il resto.
- Se un file dell'archivio è danneggiato, Unison si ferma invece di ripartire da vuoto.
- Tutto ciò che Unison modifica o elimina fuori dal proprio archivio viene prima copiato in `backups/`.
- "Spegni su questo provider" usa le impostazioni di ciascuno strumento: `skillOverrides` nel `settings.json` di Claude Code, una regola `skill` deny in `opencode.json`, un blocco gestito `[[skills.config]]` nel `config.toml` di Codex e i flag dei plugin nel `config.json` di Antigravity.

L'archivio sta in `~/Library/Application Support/Unison/` (`skills/`, `commands/`, `agents/`, `prompts.json`, `mcp.json`, `state.json`, `backups/`). `settings.json`, `local.json` (provider di questo Mac e impronte) e `mcp-secrets.json` (valori MCP, leggibile solo da te) non entrano mai nel backup su Git.

## Backup su Git

Apri **Impostazioni → Backup su Git**, inserisci l'indirizzo di un repository (SSH o HTTPS, **consigliato privato**) e collega. L'autenticazione è quella che il `git` del tuo Mac già usa (chiave SSH o portachiavi); Unison non salva credenziali e rifiuta indirizzi che le contengono. Se sia il Mac sia il repository hanno già dati, scegli quali vincono; ciò che viene sostituito finisce prima in backup.

## Privacy

Tutto resta sul tuo Mac. Unison non fa richieste di rete proprie: l'unico traffico è `git` che parla con GitHub quando importi una skill o attivi il backup su Git.

## Sviluppo

Requisiti: macOS, Rust (stable), `cargo install tauri-cli --version "^2" --locked`.

```sh
cd src-tauri
cargo tauri dev            # avvia l'app
cargo test --locked        # test end-to-end su una home temporanea
cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings
./../scripts/bundle-macos.sh   # compila Unison.app e la installa in ~/Applications
```

Il frontend è un unico file, `ui/index.html`, senza build. Vedi [AGENTS.md](AGENTS.md) per l'architettura e [docs/releasing.md](docs/releasing.md) per le release.

## Licenza

[MIT](LICENSE)
