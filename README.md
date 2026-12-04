# nahrung2sqlite

Rust CLI that converts TrustBox product data into a SQLite database and deploys it to a remote server. Supports three data sources: GS1 Switzerland's public daily dump (since 04.12.2026, the daily mode), Excel file (XLSX, Marc's monthly dump) or the TrustBox REST API.

## Prerequisites

- Rust toolchain (rustc, cargo)
- SSH access to zdavatz@65.109.137.20 (only when deploying): the deploy runs a non-interactive `scp`, so the machine needs a key authorised on the server and the server's host key in `~/.ssh/known_hosts`
- **XLSX mode:** an input `.xlsx` (default `trustbox_2_2_2026.xlsx` in the project root, override with `--xlsx`)
- **API mode:** `TRUSTBOX_USER` and `TRUSTBOX_PASSWORD` environment variables

## Usage

```bash
# From Excel file (default)
make

# From TrustBox API
TRUSTBOX_USER=myuser TRUSTBOX_PASSWORD=mypass make run-api
```

See `make help` for all available targets.

### Daily dump (default for the daily run)

GS1 Switzerland publishes every night (01–03 o'clock) a reduced Trustbox data set of all *active*
items, licence CC BY-SA: `https://id.gs1.ch/01/07612345001289` (CSV, used here) and
`https://id.gs1.ch/01/07612345001272` (JSON); both redirect to `downloads.gs1.ch`. 04.12.2026:
86'707 rows, 30 columns.

```bash
./target/release/nahrung2sqlite --dump --gpc "xlsx/trustbox_Dump, 30.11.2026.xlsx" --out db/nahrung.db
```

`Items` keeps the columns of the monthly dump (`_category` as `Gdsn3BaseModel::GDSNBaseUnit` /
`GDSNPackage`, `GTIN`, `GLN`, `Artikelkurzbezeichnung___Sprache___de` …, weights as `281 GRM`), so
readers of `nahrung.db` keep working, and adds what only the daily dump has: `Firma` (data owner),
`Bezeichnung_de/fr/it/en` (long descriptions), `Nettoinhalt`, `Letzte_Aenderung`, `Dump_Datum`.
The daily dump lacks the monthly dump's 61 GPC attribute columns (`gpc_*`: gluten-free, vegan,
organic …); `--gpc <xlsx>` adds them from a monthly dump by GTIN + GLN (407 rows on 04.12.2026).
Neither dump has ingredients or allergens. Under 10'000 rows nothing is written and the last
database stays. cosmon's daily run (`scripts/hersteller_taeglich.sh`) pulls, builds and runs this
every evening with the newest workbook in `xlsx/`.

### Flags

| Flag | Meaning |
| --- | --- |
| `--dump` | Download GS1's public daily dump and build from it |
| `--dump-file <file>` | The same from a downloaded dump CSV |
| `--gpc <xlsx>` | With `--dump`: GPC attributes from a monthly dump, by GTIN + GLN |
| `--api` | Read from the TrustBox REST API instead of an XLSX file |
| `--xlsx <file>` | Input workbook (default `trustbox_2_2_2026.xlsx`) |
| `--out <path>` | Output database path; parent directories are created (default `nahrung.db`) |
| `--no-deploy` | Build the database locally only, skip the `scp` deploy |

Local build from a dated dump, without touching the remote server:

```bash
cargo build --release
./target/release/nahrung2sqlite \
  --xlsx "xlsx/trustbox_Dump, 30.11.2026.xlsx" \
  --out db/nahrung.db \
  --no-deploy
```

By convention input workbooks live in `xlsx/` and generated databases in `db/`; both are gitignored.

## Performance and dependencies

The rows of a sheet are inserted in one transaction: the 30.11.2026 dump (99'801 rows) builds in
about 7 seconds. Without it every row was a commit of its own with a disk sync, and the same dump
would have taken hours. `Cargo.lock` is committed, so a build uses the tested dependency versions:
calamine 0.26 does not compile with `zip` 2.6 (a fresh resolve on 02.12.2026 picked it), it needs
`zip` 2.4.2.

## How It Works

### XLSX mode (default)
1. Reads the input workbook (default `trustbox_2_2_2026.xlsx`, or `--xlsx <file>`) using the calamine library
2. Creates the SQLite database (default `nahrung.db`, or `--out <path>`) with one table per Excel sheet
3. Row 1 becomes column headers, row 2 (metadata) is skipped, rows 3+ are data

### API mode (`--api`)
1. Fetches all items from `https://trustbox.firstbase.ch/api/v1` using Basic Auth
2. Uses cursor-based pagination to retrieve items in chunks
3. Discovers columns dynamically from JSON response keys
4. Creates the database with an `Items` table

### Both modes
- Column/table names are sanitized (non-alphanumeric chars become `_`)
- All values stored as TEXT
- Deploys the database via `scp` to `zdavatz@65.109.137.20:/var/www/pillbox.oddb.org/`, unless `--no-deploy` is given

## Data notes

The TrustBox dump is not unique by GTIN. In the 30.11.2026 dump (99'801 rows, 75 columns, 97'899
distinct GTINs, 466 GLNs):

- 1'416 GTINs occur more than once (2'958 rows). In every case the target market is identical (756) but the GLN differs — the same GTIN is published by several data owners.
- 110 of those carry the same GTIN once as `GDSNBaseUnit` and once as `GDSNPackage`.
- 358 rows have no GTIN at all — they are not articles but `Participant` (354) and `SubscriptionGDSN` (4) rows; the 74 uncategorised rows of the October dump are gone. 3 rows carry the placeholder GTIN `00000000000000`.

| Dump | Rows | Distinct GTINs | GTIN + GLN pairs | Duplicate GTINs |
| --- | --- | --- | --- | --- |
| 31.07.2026 | 96'286 | 94'431 | 95'859 | 1'302 |
| 30.09.2026 | 97'921 | 95'973 | 97'491 | 1'392 |
| 31.10.2026 | 101'060 | 99'106 | 100'628 | 1'395 |
| 30.11.2026 | 99'801 | 97'899 | 99'443 | 1'416 |

From July to September 2'169 GTIN + GLN pairs were added and 537 removed, from September to October 3'141 added and 4 removed, from October to November 911 added and 2'096 removed. November brought one new column, `gpc_formation_50160000_20000352` (filled for 8 rows).

This is by design. GS1 Switzerland confirmed (19.08.2026) that a GDSN item is keyed by
**GTIN + sender GLN + target market**; TrustBox is Switzerland-only, so the target market is always
756 and the same article can be published by several suppliers.

So a lookup by GTIN alone can return several rows — keep them all and carry the GLN. There is no
authoritative tie-break in the dump: the GTIN's GS1 company prefix identifies a supplier GLN in only
368 of the 1'395 duplicate cases, and the dump has no last-changed column.
