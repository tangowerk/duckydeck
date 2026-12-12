# IPC – Daemon ↔ Clients (v2)

Socket: `$XDG_RUNTIME_DIR/luneodeck/luneodeck.sock` (Verzeichnis `0700`). Ein JSON-Objekt pro Zeile. Der Daemon sendet `"v": 2` und beantwortet Anfragen mit `"v": 1` oder `2` (v2 fügt nur Befehle hinzu: `get_config`, `set_slot`); andere Versionen bekommen `unsupported version`. Typen: `luneodeck-core/src/ipc.rs`. Clients sind CLI, Editor und z. B. luneo (Setup-Seite, MCP).
Der Daemon bricht den Start ab, wenn schon ein Daemon auf dem Socket lauscht; eine verwaiste Socket-Datei wird ersetzt.

## Requests

| `cmd` | Felder | Wirkung |
|---|---|---|
| `status` | – | nur Status |
| `set_profile` | `profile` | Profil wechseln, Seite 1 (Laufzeit, `config.toml` bleibt unverändert) |
| `set_page` | `page` (ab 1) | Seite des aktiven Profils, schließt einen offenen Ordner |
| `set_brightness` | `brightness` (0–100) | Helligkeit bis zur nächsten Config-Änderung |
| `reload` | – | Systemschrift, Theme und Config neu laden, neu zeichnen (Font-Hook) |
| `subscribe` | – | Antwort wie `status`, danach Events bis der Client trennt |
| `learn` | – | wie `subscribe`, zusätzlich Events `slot_pressed` mit `slot: {kind: key\|dial, index (ab 1)}`; solange die Verbindung offen ist, führt das Gerät keine Actions aus (Tasten, Regler, Strip-Tippen wählen nur den Slot; Swipe blättert weiter) und wechselt kein Profil per Fenster. Endet mit der Verbindung (auch bei Absturz des Editors) |
| `preview` | `profile`, `page` (ab 1, Default 1) oder `folder` | rendert die Seite ohne das Gerät zu ändern: Status plus `preview` = `{rev, keys[8], dials[4]}` (PNG-Pfade unter `$XDG_RUNTIME_DIR/luneodeck/preview/`, `rev` im Dateinamen; ältere Bilder werden gelöscht) |
| `list_actions` | – | Status plus `actions`: alle Actions für den Editor (`library::Item`: `id`, `group`, `label`, `icon`, `slot` `key`/`dial`, `params` mit `name`/`default`/`optional`, `long_press`, `available` = auf diesem System ausführbar (Programme im PATH, Dispatches nur unter Hyprland)) |
| `get_config` | `profile` (optional) | Status plus `config` (siehe unten): Einstellungen, alle Profile (oder nur `profile`) mit ihren Slots, Probleme. Ändert nichts |
| `set_slot` | `profile`, `page` (ab 1, Default 1) oder `folder`, `kind` (`key`/`dial`), `index` (ab 1), `binding` (`{action, args?, label?, icon?}` wie im Profil, `null` leert) | schreibt die Profildatei wie der Editor (Kommentare bleiben; ein eingebautes Profil bekommt dabei seine eigene Datei), lädt sofort neu und sendet `config_changed`. Abgelehnt, wenn die Änderung ein neues Problem bringt (unbekannte Action, fehlendes Argument, falscher Slot-Typ …); Antwort: Status |

```json
{"v":2,"cmd":"set_page","page":2}
{"v":2,"cmd":"set_slot","profile":"default","page":1,"kind":"key","index":3,"binding":{"action":"system.lock","label":"Lock"}}
{"v":2,"cmd":"set_slot","profile":"default","folder":"power","kind":"key","index":1,"binding":null}
```

### `config`

```json
{"dir":"/home/user/.config/luneodeck",
 "settings":{"brightness":60,"screensaver_minutes":10,"profile":"default"},
 "profiles":{"default":{"name":"Default","device":"plus","builtin":true,
   "match":{"class":"^kitty$"},
   "pages":[{"keys":[{"action":"window.workspace","args":{"n":1}},null],"dials":[…]}],
   "folders":{"power":{"keys":[…],"dials":[]}}}},
 "problems":[],
 "error":"…"}
```

- `profiles`: nach Id, eingebaute eingeschlossen; `builtin` = noch keine eigene Datei (die erste Änderung legt sie an). `device` ist das Modell, für das das Profil gebaut ist (`status.profiles` nennt nur die des verbundenen Decks).
- Slots wie in der Datei: `null` = leer, leere Slots am Ende fehlen. `args` fehlt, wenn leer; `match`, `font`, `label`, `icon` fehlen, wenn nicht gesetzt.
- `problems`: was `luneodeck check` meldet (unbekannte Actions, fehlende Programme …).
- `error`: nur solange eine Datei nicht lädt; der Daemon zeigt dann die letzte gültige Konfiguration, und genau die steht in `config`.

## Antwort

```json
{"v":2,"ok":true,"status":{"connected":true,"serial":"A00…","profile":"default","profiles":["default"],"page":1,"pages":1,"brightness":60}}
{"v":2,"ok":false,"error":"unknown profile \"nope\""}
```

`status.folder` und `status.serial` fehlen, wenn kein Ordner offen bzw. kein Gerät verbunden ist.

## Events (nach `subscribe`)

```json
{"v":2,"event":"profile_changed","status":{…}}
```

`device_connected`, `device_disconnected`, `profile_changed` (Profil, Seite, Ordner oder Helligkeit), `config_changed` (Config-Dateien geändert und neu geladen, extern bearbeitet oder per `set_slot`), nur bei `learn`: `slot_pressed`. Jedes Event enthält den vollständigen Status – Clients müssen nichts zusammensetzen. Langsame Clients verlieren ältere Events (Puffer 32), das nächste Event ist trotzdem vollständig.
Noch nicht umgesetzt: `key_state`, `config_error` (bis dahin: `get_config` → `config.error`).

## CLI

`luneodeck check | export <profil> [--json] | icons [--json] | apps [--json] | edit …` arbeiten ohne Daemon direkt auf den Dateien. `luneodeck status | actions | learn | preview <profil> [<seite>|<ordner>] | reload | profile <name> | page <n> | brightness <0-100> | subscribe | version`, jeweils mit `--json` (Antwort-Zeile unverändert). `subscribe` gibt immer JSON-Zeilen aus, die erste ist die Status-Antwort. Exit-Code 1 bei Fehlern des Daemons, 2 bei falscher Bedienung.
