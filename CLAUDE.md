# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

Single-binary Rust CLI that converts TrustBox product data into a SQLite database (`nahrung.db`) and deploys it via `scp` to a remote server. Three data source modes: GS1's public daily dump (`--dump`, since 04.12.2026; cosmon's daily run uses it), XLSX file (Marc's monthly dump) or TrustBox REST API.

## Commands

- **Build:** `cargo build --release`
- **Run from XLSX:** `make run` — builds, copies xlsx into target/release, runs conversion + scp deploy
- **Run from API:** `make run-api` — requires `TRUSTBOX_USER` and `TRUSTBOX_PASSWORD` env vars
- **Build + run (XLSX):** `make` (or `make all`)
- **Local build, no deploy:** `./target/release/nahrung2sqlite --xlsx "xlsx/<dump>.xlsx" --out db/nahrung.db --no-deploy`
- **Check:** `cargo check`
- **Test:** `cargo test`
- **Clean:** `make clean`

## Architecture

Single-file project (`src/main.rs`). No modules or library crate.

**Daily dump mode** (`--dump` / `--dump-file`, `dump_rows`, `write_items`): CSV from `https://id.gs1.ch/01/07612345001289` (Marc Schneider, GS1, 04.12.2026: trustbox docked to GS1's API hub; renewed nightly 01–03, active items only, CC BY-SA). Written into `Items` with the monthly dump's column names (category as `Gdsn3BaseModel::GDSN<Category>`, weights `281 GRM`) plus `Firma`, `Bezeichnung_de/fr/it/en`, `Nettoinhalt`, `Letzte_Aenderung`, `Dump_Datum`; `--gpc <xlsx>` joins the monthly dump's 61 `gpc_*` columns by GTIN + GLN (the daily dump has none of them; user chose to keep them, 04.12.2026). The dump is read before the old database is removed; under 10'000 rows it fails. Neither dump carries ingredients or allergens.

**Two further execution paths selected by `--api` flag:**
- **XLSX mode** (`fetch_from_xlsx`): calamine reads Excel → `process_sheet` per sheet → row 1 headers, skip row 2, insert rows 3+
- **API mode** (`fetch_from_api`): reqwest + Basic Auth → cursor-based pagination via `x-item-cursor` header → discovers columns from JSON keys → inserts into `Items` table

**Shared helpers:** `create_table`, `insert_values`, `sanitize_column_name`, `sanitize_table_name`, `copy_to_remote`, `arg_value`

**Dependencies:** calamine (Excel), rusqlite with `bundled` (SQLite), reqwest with `blocking`+`json`+`rustls-tls` (HTTP), serde_json (JSON parsing), anyhow (errors).

## CLI Flags

`arg_value()` parses `--flag <value>` pairs off `std::env::args()`; all flags are optional and the no-flag behaviour is the historical one.

- `--dump` — download GS1's daily dump; `--dump-file <csv>` the same from a file; `--gpc <xlsx>` adds the monthly GPC attributes
- `--api` — read from the TrustBox REST API instead of XLSX
- `--xlsx <file>` — input workbook (default `trustbox_2_2_2026.xlsx`)
- `--out <path>` — output database path; parent dirs are created via `fs::create_dir_all` (default `nahrung.db`)
- `--no-deploy` — skip the `scp` deploy, build locally only

Convention: input workbooks in `xlsx/`, generated databases in `db/`. Both are covered by the existing `.gitignore` patterns (`*.xlsx`, `*.db`, `nahrung.db`) — the dumps are customer data and must never be committed.

## Important Details

- Default XLSX filename: `trustbox_2_2_2026.xlsx` (override with `--xlsx`)
- Default output filename: `nahrung.db` (override with `--out`)
- API base URL: `https://trustbox.firstbase.ch/api/v1`
- API credentials via env vars: `TRUSTBOX_USER`, `TRUSTBOX_PASSWORD`
- API pagination chunk size: 100 items per request
- Remote deploy target hardcoded in `main.rs` and `Makefile`; suppress with `--no-deploy`
- The deploy uploads `nahrung.db.neu` with a non-interactive `scp -o BatchMode=yes` and renames it with `ssh` (04.12.2026), so nobody downloads half a file: it needs an SSH key authorised on the server and the host key in `~/.ssh/known_hosts`, otherwise it fails with `Host key verification failed` after the database has already been built
- `reqwest` uses `rustls-tls` with `default-features = false` — the previous native-tls default needed system OpenSSL + `pkg-config`, which broke the build on machines without them
- All SQLite columns are TEXT type regardless of source data
- `process_sheet` inserts a sheet's rows in one transaction (`BEGIN` … `COMMIT`): the 30.11.2026 dump builds in about 7 s; row by row, each a commit with a disk sync, it took hours (02.12.2026)
- `Cargo.lock` is committed (it was in `.gitignore`): calamine 0.26 does not compile with `zip` 2.6, which a fresh resolve picked on 02.12.2026; the lock keeps `zip` 2.4.2

## Data Quality (TrustBox dump)

The dump is **not unique by GTIN**. Measured on the 30.11.2026 dump (99'801 rows, 75 columns;
97'899 distinct GTINs, 99'443 distinct GTIN + GLN pairs, 466 GLNs):

- 1'416 GTINs occur more than once (2'958 rows); in every case same target market (756) but **different GLN** — the same GTIN is published by several data owners
- 110 of those appear as both `GDSNBaseUnit` and `GDSNPackage`
- 358 rows have no GTIN — these are not articles but 354 `Participant` rows and 4 `SubscriptionGDSN` rows; 3 rows carry the placeholder `00000000000000`

Compared with the 31.10.2026 dump (101'060 rows, 74 columns, 1'395 duplicate GTINs): −1'259 rows,
made up of 911 new and 2'096 removed GTIN + GLN pairs; one new column `gpc_formation_50160000_20000352`
(8 rows filled). (30.09. → 31.10.2026: +3'139 rows, 3'141 new and 4 removed pairs.) (31.07. → 30.09.2026: +1'635 rows,
2'169 new and 537 removed pairs.)

This is **by design, not a data defect**. Per GS1 Switzerland (19.08.2026): the unique key of a
GDSN item is **GTIN + sender GLN + target market**, and TrustBox follows the same GDSN rules as
firstbase. Since TrustBox is Switzerland-only, the target market is always 756, so GTIN + GLN is
the effective key — the same article may legitimately be published by several suppliers.

Consequence for lookups: **GTIN alone is not a primary key.** A match should return all rows and
expose the GLN. If exactly one record must be picked, there is no authoritative tie-break in the
data — the GS1 company prefix of the GTIN identifies the brand owner and matches a supplier GLN in
only ~26 % of the duplicate cases (measured on a 7-digit prefix: 368 of 1'395 unique, 1'022 with
no prefix match), and there is no last-changed column to fall back on.
