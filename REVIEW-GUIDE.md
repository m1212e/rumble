# Review-Leitfaden: rumble Engine (Rework)

Arbeitsdokument fürs Review, nicht zum Committen gedacht. Hake ab, was erledigt ist.

## 0. Was eigentlich reviewt wird

Der Diff `main…rework` zeigt nur einen Teil der Geschichte. Die Rust-Engine kam schon mit
PR #40 (15.–19.12.) auf `main`. `main` hatte dann **zwei** Implementierungen nebeneinander:

- die alte, handgeschriebene Library (rumble 0.x: Pothos + Yoga + Drizzle) in `lib/`
- die neue Engine in `engine/` (Rust auf Toasty, nach wasm kompiliert, mit TS-Wrapper)

Der Rework-Branch löscht die alte Library, verschiebt `engine/` nach `lib/` und baut aus
(MCP, Batching, Planned Reads, Härtungen, Refactors). Komplett KI-geschrieben und noch nie
von dir gelesen ist damit im Grunde **die ganze Engine**:

| Teil                            | Pfad                         | Zeilen  |
| ------------------------------- | ---------------------------- | ------- |
| Engine (Crate `rumble-rs`)      | `lib/crates/rumble/src`      | ~13.300 |
| wasm-Bindings + JS-Treiber      | `lib/crates/rumble-wasm/src` | ~2.200  |
| TS-Paket (API, Treiber, Client) | `lib/ts`                     | ~4.100  |

Das ist zu viel für Zeile-für-Zeile in einem Rutsch. Das Ziel ist deshalb: Du verstehst
die **Konzepte** und die **sicherheitskritischen Pfade** vollständig, und den Rest prüfst du
über Tests, Stichproben und Tools.

## 1. Das große Bild: vorher vs. jetzt

| Thema      | rumble 0.x (vorher)                                                      | Engine (jetzt)                                                                                                              |
| ---------- | ------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------- |
| Schema     | Pothos baut GraphQL aus Drizzle                                          | `async-graphql` (dynamisches Schema) in Rust, aus einem Katalog der Modelle                                                 |
| DB-Zugriff | Drizzle relational queries, mehrere Statements, `resolveRelationalRules` | Toasty (Rust-ORM); Reads werden zu **einem** SQL-Statement pro Root-Feld kompiliert                                         |
| Abilities  | `where`-Objekte für Drizzle                                              | Filter-Builder `(p) => p.ownerId.eq(id)` → Toasty-Ausdrücke; Filter im `WHERE`, Spaltenmasken als `CASE WHEN` **in der DB** |
| Server     | Yoga, SOFA für REST                                                      | eigene Transports in Rust: HTTP, SSE, WebSocket, REST, MCP, Webhooks                                                        |
| Live-Daten | `liveQuery`, `pubsub().updated(id)` von Hand                             | Query-Subscriptions („Zwillinge“ jeder Query), Writes melden sich selbst, Gruppen + Batching                                |
| TS-Seite   | die Library selbst                                                       | dünner Wrapper um die wasm-Engine (`lib/ts/index.ts`)                                                                       |
| Rust-Seite | –                                                                        | gleiche Engine als typisierte Rust-API (`typed.rs`, `setup.rs`, axum/tower)                                                 |

Merksatz: **Die Engine entscheidet alles, der Host liefert nur drei Dinge:** den
DB-Treiber (SQL ausführen), den Request-Kontext (wer fragt?) und eigene Resolver.

## 2. Lebenslauf einer Anfrage

```
Request (fetch / axum / tower)
  └─ Transport          http.rs · ws.rs · rest.rs · mcp.rs · webhook.rs     (TS: transport.ts)
      └─ Kontext        Host-Funktion → Session (session.rs)
          └─ Abilities  Regeln für Modell+Aktion auflösen (abilities.rs) → Filter, Limit, Spaltenmasken
              └─ Schema async-graphql, generierte Felder (graphql/, where_input.rs, guard.rs)
                  └─ Read  plan.rs: ganze Selektion → 1 SQL (json_agg, Masken, Limits)
                  │         ↳ Fallback loader.rs: eine Query pro Relations-Ebene
                  │         ↳ batch.rs: gleiche Statements zur gleichen Zeit → 1 Roundtrip
                  └─ Write  tools.ts / typed.rs → tx.rs (Transaktion bzw. Savepoint, Ability-Check danach)
                              └─ Ankündigung → pubsub.rs → betroffene Query-Subscriptions
  Treiber: Toasty → (wasm) rumble-wasm/driver.rs → JS pg-Pool (lib/ts/driver.ts)
```

Query-Subscriptions (`graphql/subscription.rs`, `multiplex.rs`):

1. Die Subscription läuft einmal und merkt sich, welche Zeilen sie hält.
2. Bei einer Änderung prüft sie, ob die Zeile sie betrifft. Bei fremden Zeilen fragt sie per
   `COUNT`, ob die Zeile neu reinkommen könnte. Nur dann folgt ein neuer Lauf, mit Debounce.
   Ergebnisse, die sich nicht geändert haben, werden nicht verschickt (Dedupe).
3. Subscriptions mit gleicher Anfrage und gleich aufgelösten Abilities bilden eine **Gruppe**
   (Fingerprint). Die Gruppe läuft einmal und verteilt das Ergebnis an alle Mitglieder.
   Ausnahme: Sobald Host-Code den Kontext gesehen hat (Custom Fields, App-Filter), wird nicht
   geteilt.
4. Viele Gruppen mit demselben SQL, nur anderen Parametern, fasst `batch.rs` zu einem
   Statement zusammen (`VALUES`-Liste).
5. Änderungen von außerhalb der Engine: `updated()` von Hand oder `change_feed.rs`
   (Postgres Logical Decoding).

## 3. Design-Entscheidungen, die du bewusst abnicken solltest

Zu jeder Entscheidung lohnt die Frage, ob du sie genauso treffen würdest.

1. **Toasty als Fundament.** Toasty ist jung, und die Engine umgeht schon mehrere Lücken
   (README, Abschnitt „Waiting on Toasty“; `sql_bridge.rs` schreibt markierte Ausdrücke in
   rohes SQL um). Das ist das größte Abhängigkeitsrisiko.
2. **Abilities in der Datenbank.** Sicher und schnell, aber nur, wenn jeder Pfad den Filter
   wirklich anwendet. Die Ausnahmen sind App-Filter (`filter().by()`): Dort sieht Host-Code
   ganze Zeilen, deshalb wird alles selektiert und nicht geteilt.
3. **Ein Statement pro Read, mit Fallback.** `plan.rs` ist der komplexeste Teil (~1.000
   Zeilen). Der Fallback `loader.rs` muss dasselbe Ergebnis liefern. Zwei Implementierungen
   derselben Semantik sind ein Drift-Risiko.
4. **wasm-Brücke.** Pro Read geht genau ein JSON-String über die Grenze. Toasty startet
   tokio-Tasks, deshalb pumpt `rumble-wasm/runtime.rs` eine tokio-Runtime aus der
   JS-Event-Loop. Das ist subtil und betrifft alles in TS.
5. **Writes.** Jeder Write läuft in einer eigenen Transaktion, wenn der Treiber `begin`
   kann; sonst wird ein abgelehnter Write durch Löschen bzw. Wiederherstellen rückgängig
   gemacht. Die Abilities werden _nach_ dem Write geprüft (darf die Zeile noch mir gehören?).
   Innerhalb einer Transaktion bekommt jeder Write einen Savepoint.
6. **Query-Subscriptions statt liveQuery.** Gruppen, Fingerprints, Debounce und Batching
   machen die Sache schnell, aber auch zur Stelle, wo Rechte am leichtesten „durchsickern“
   könnten: Bekommt ein Mitglied je ein Ergebnis, das mit fremden Abilities entstanden ist?
7. **MCP.** Die API wird automatisch zu KI-Tools. `hide_from_ai` versteckt Modelle und
   Spalten. Bestätigungspflichtige Tools liefern ein HMAC-Token, Origins werden geprüft.
   Hier sitzt viel Sicherheitslogik, die es in 0.x gar nicht gab.

## 4. Reihenfolge fürs Review

Jeder Schritt ist eine eigene Sitzung (45–90 min). Gehen wir zusammen durch: Ich erkläre
das Modul, du liest, wir halten Fragen und Funde fest. Die Tests dienen als Spezifikation:
Lies erst den Test, dann den Code.

- [ ] **1. Orientierung (Außensicht)**
      README; `example/src/main.ts` (kommentierte Beispiel-App); `lib/ts/index.ts` (die
      öffentliche TS-API); `lib/crates/rumble/src/lib.rs` (Re-Exports = öffentliche Rust-API).
      _Ziel:_ Was kann ein Nutzer, und welche Fäden halte ich in der Hand?
- [ ] **2. Sicherheitskern: Abilities und Session**
      `abilities.rs`, `session.rs`, `filter.rs`, `where_input.rs`, TS `abilities.ts`, `filters.ts`.
      Tests: `test/abilities.test.ts`, `perRowColumns`, `relationalRules`, `where-filters`.
      _Ziel:_ Wie wird aus Regeln + Kontext ein Filter und eine Maske? Kann eine Regel „aus
      Versehen alles erlauben“ (leere Regeln, Fehler in dynamischen Regeln, `or`)?
- [ ] **3. Lesen: Planner und Loader**
      `plan.rs`, `loader.rs`, `graphql/queries.rs`, `value.rs`, `batch.rs`.
      Tests: `plannedReads.test.ts`, `conference.test.ts`, `tests/reads.rs`.
      _Ziel:_ Der Fluss vom Selektionsbaum zum SQL. Wird der Ability-Filter auf **jeder**
      Ebene angewandt? Wann greift der Fallback?
- [ ] **4. Schreiben und Transaktionen**
      `tx.rs`, `lib.rs` (Write-Pfad), `typed.rs`, TS `tools.ts`, `driver.ts`, `rumble-wasm/driver.rs`.
      Tests: `writes.test.ts`, `transactions.test.ts`, `tests/api.rs`.
      _Ziel:_ Kann ein abgelehnter Write Spuren hinterlassen oder Änderungen ankündigen?
- [ ] **5. Live-Daten: Subscriptions, Gruppen, Batching**
      `pubsub.rs`, `graphql/subscription.rs`, `multiplex.rs`, `batch.rs`, `change_feed.rs`, TS `pubsub.ts`.
      Tests: `subscriptions.test.ts`, `subscriptionStatements.test.ts`, `conference.test.ts`.
      _Ziel:_ Wann läuft eine Subscription neu, und wer bekommt welches Ergebnis?
- [ ] **6. Transports und Angriffsfläche**
      `http.rs`, `guard.rs`, `ws.rs`, `rest.rs`, `mcp.rs`, `webhook.rs`, `ui.rs`, `axum.rs`, `tower.rs`, TS `transport.ts`.
      Tests: `http.test.ts`, `mcp*.test.ts`, `rest.test.ts`, `tests/transports.rs`.
      _Ziel:_ CORS, Origins, Limits, Auth-Fehler, MCP-Bestätigung. Am besten zusätzlich
      `/security-review` laufen lassen.
- [ ] **7. Brücke und TS-Paket**
      `rumble-wasm/*` (builder, engine, runtime, tracing_js), `lib/ts/catalog.ts`, `options.ts`,
      `telemetry.ts`, `lib/ts/client/*`.
      _Ziel:_ Was passiert an der Grenze JS ↔ Rust (Fehler, Typen, Lebensdauer)?
- [ ] **8. Build, CI, Paket**
      `tsdown.config.ts`, `package.json`-Scripts, `.github/workflows`, `lefthook.yml`, `test/pack`, `test/workerd`.

## 5. Pro Modul: so prüfen

1. **Kopfkommentar lesen.** Jedes Modul sagt am Anfang, was es tut. Stimmt das mit dem
   Code überein?
2. **Tests als Spezifikation lesen.** Fehlt ein Verhalten, das du erwarten würdest?
3. **Einen Pfad konkret verfolgen**, z. B. mit `RUMBLE_LOG_SQL=1 bun test <datei>`: das
   SQL ansehen, das wirklich rausgeht.
4. **Auf typische KI-Muster achten:** doppelte Logik (z. B. plan.rs vs. loader.rs),
   verschluckte Fehler (`let _ =`, `.ok()`, `unwrap_or_default` auf Sicherheitspfaden),
   übergeneralisierte Abstraktionen, Kommentare, die etwas behaupten, was der Code nicht tut.
5. **Fragen an mich:** „Warum ist X so gelöst?“ Ich kann die Commit-Historie und
   Alternativen heranziehen.
6. **Funde** unten notieren, mit Datei:Zeile.

Werkzeuge:

- `bunx fallow audit` / fallow-MCP: toter Code, Duplikate, Komplexitäts-Hotspots
- `cargo clippy -p rumble-rs --all-features --tests`
- `/code-review` pro Modul als zweite Meinung (nach dem eigenen Lesen)
- Coverage: `bun test --coverage`; Rust mit `cargo-llvm-cov` (siehe unten)

## 6. Bekannte Bugs (aus dem Test-Ausbau, als `test.failing` / `#[should_panic]` markiert)

**TS-Client (`lib/ts/client/request.ts`)**

- Nachdem alle Abonnenten weg sind, bekommt ein neuer `subscribe` nichts mehr (`share` verschluckt den Pull, :89-113, :285-291).
- Bei Cache-Treffer überschreiben alte Daten die neuen (:364).
- `subscribe` auf eine Mutation sendet sie ein zweites Mal (:403-430).

**Pubsub (`lib/ts/pubsub.ts`)**

- `postgresPubSub` entfernt beim Stoppen den `notification`-Listener nicht (:50-56).
- Wirft `publish` synchron, wird danach nie wieder etwas publiziert (:126).

**Telemetry**

- Gibt ein Redactor Bigints oder zyklische Werte zurück, geht der Span verloren (`lib/ts/telemetry.ts:86`).
- Ohne registriertes otel-SDK steht in jeder Logzeile eine Trace-ID aus lauter Nullen.
- REST- und MCP-Operationen haben keinen `operation.name`.
- Verschachtelte Variablen kommen beim Redactor als JSON-Text an (`rumble-wasm/tracing_js.rs`).
- `event_index` bei geteilten Läufen ist fraglich (`graphql/subscription.rs:229`).

**Schema/Katalog**

- Eine `many`-Relation ohne Gegenrichtung erzeugt ein ungültiges Schema (`graphql/mod.rs:437`, `catalog.ts:247`).

**MCP**

- Das Count-Tool eines per `hide_from_ai` versteckten Modells wird trotzdem angeboten (`mcp.rs:385-391`).

**Engine (Rust)**

- NULL in nullable Array-Spalte → „expects an array“ statt `null` (`graphql/mod.rs:427-428`).
- Filter auf DB-Enum-Spalte lässt den Connection-Worker panicken (Enum-Typ gebunden, toasty-driver-postgresql `todo!`).
- Query-Subscription auf fehlende/gelöschte Zeile endet statt zu warten (`graphql/subscription.rs:237-240`).

**Lesen (Planner/Loader)**

- **Sicherheit:** Regel auf NULL-Spalte einer verknüpften Tabelle (`author.email IS NULL`) wird im Fallback zu `true` → alle Zeilen frei (Toasty 0.12, über `loader.rs:420`).
- NULL in uuid/json/date/… wird zu `""`, NULL-Enum zu Fehler (`plan.rs:161/164`, `format('%s')`).
- Leere konvertierte Arrays kommen als `null` (`plan.rs:173`).
- Explizites Limit = Ability-Limit fällt aufs Default-Limit zurück (`loader.rs:259`, `a > e`).
- Leeres `Or` wird `()` statt FALSE (`plan.rs:224`).
- Nativer toasty-driver-postgresql kann uuid/date/numeric/enum/json-Parameter nicht binden (`todo!`); Fallback auf numeric/bytea stürzt ab.

**Nur notiert, ohne Test**

- `mcp: { allowedOrigins: undefined }` crasht beim Start: explizites `undefined` in Daten-Optionen.
- `toDriver` hält einen nackten pg `Pool` für einen Driver (latent).
- Bestätigungs-Tokens sind nur pro Instanz einmalig (mit gemeinsamem Secret auf jeder Instanz einlösbar).

## 7. Funde aus dem Review

| #   | Datei:Zeile                           | Was                                                                                                                                                                                          | Schwere                                                 |
| --- | ------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------- |
| 1   | `lib/ts/abilities.ts:39` (`toFilter`) | `where` nimmt nur rumbles Filter-Builder, nicht Drizzles Objekt-Syntax (RQB v2). Bruch zu 0.x, unergonomisch. Spezifikationstests: `drizzleCompat.test.ts`, `types/drizzle-compat.test-d.ts` | hoch, **behoben** (`fromObject` in `lib/ts/filters.ts`) |
| 2   | `example/src/main.ts:137`             | `db` im Resolver (Engine-Tools) verdeckt das Drizzle-`db` oben in der Datei                                                                                                                  | niedrig                                                 |
