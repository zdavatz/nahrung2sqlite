use anyhow::{Context, Result};
use calamine::{open_workbook, Reader, Xlsx};
use reqwest::blocking::Client;
use rusqlite::{params, Connection};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;

const OUTPUT_FILE: &str = "nahrung.db";
const XLSX_FILE: &str = "trustbox_2_2_2026.xlsx";
const API_BASE_URL: &str = "https://trustbox.firstbase.ch/api/v1";
const CHUNK_SIZE: u32 = 100;
/// GS1 Switzerland's public daily Trustbox dump (CSV) as a GS1 Digital Link;
/// it redirects to the file of the night (renewed between 01 and 03 o'clock).
const DUMP_URL: &str = "https://id.gs1.ch/01/07612345001289";
/// Below this many rows a dump is taken as broken and nothing is written.
const MIN_DUMP_ROWS: usize = 10_000;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let use_api = args.iter().any(|a| a == "--api");
    let use_dump = args.iter().any(|a| a == "--dump");
    let dump_file = arg_value(&args, "--dump-file");
    let gpc_file = arg_value(&args, "--gpc");
    let no_deploy = args.iter().any(|a| a == "--no-deploy");
    let xlsx_file = arg_value(&args, "--xlsx").unwrap_or_else(|| XLSX_FILE.to_string());
    let output_file = arg_value(&args, "--out").unwrap_or_else(|| OUTPUT_FILE.to_string());

    // Create the output directory if the target path lives in a subfolder (e.g. db/).
    if let Some(parent) = Path::new(&output_file).parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).context("Failed to create output directory")?;
        }
    }

    // The dump is read before the old database is touched: a failed download
    // leaves the last database in place.
    let dump = if use_dump || dump_file.is_some() {
        let text = match &dump_file {
            Some(f) => fs::read_to_string(f).with_context(|| format!("Failed to read {f}"))?,
            None => {
                println!("Downloading the Trustbox dump {DUMP_URL}");
                download(DUMP_URL)?
            }
        };
        let gpc = match &gpc_file {
            Some(f) => {
                println!("GPC attributes from {f}");
                gpc_attributes(f)?
            }
            None => GpcAttributes::default(),
        };
        Some(dump_rows(&text, &gpc)?)
    } else {
        None
    };

    if Path::new(&output_file).exists() {
        fs::remove_file(&output_file).context("Failed to remove existing database")?;
    }

    let conn = Connection::open(&output_file).context("Failed to create SQLite database")?;

    if let Some((headers, rows)) = dump {
        println!(
            "Writing {} rows from the daily dump to {}",
            rows.len(),
            output_file
        );
        write_items(&conn, &headers, &rows)?;
    } else if use_api {
        println!("Fetching data from TrustBox API...");
        fetch_from_api(&conn)?;
    } else {
        println!("Converting {} to {}", xlsx_file, output_file);
        fetch_from_xlsx(&conn, &xlsx_file)?;
    }

    println!("Database created successfully: {}", output_file);

    if no_deploy {
        println!("Skipping remote deploy (--no-deploy).");
    } else {
        println!("\nCopying database to remote server...");
        copy_to_remote(&output_file)?;
    }

    println!("Done!");
    Ok(())
}

/// Return the value following a `--flag` on the command line, if present.
fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

// --- API mode ---

fn fetch_from_api(conn: &Connection) -> Result<()> {
    let user =
        std::env::var("TRUSTBOX_USER").context("TRUSTBOX_USER environment variable not set")?;
    let password = std::env::var("TRUSTBOX_PASSWORD")
        .context("TRUSTBOX_PASSWORD environment variable not set")?;

    let client = Client::new();

    // First pass: fetch all items to discover all column names and collect data
    let mut all_items: Vec<Value> = Vec::new();
    let mut cursor: Option<String> = None;

    loop {
        let url = format!("{}/items?count={}", API_BASE_URL, CHUNK_SIZE);
        let mut request = client.get(&url).basic_auth(&user, Some(&password));

        if let Some(ref c) = cursor {
            request = request.header("x-item-cursor", c);
        }

        let response = request.send().context("API request failed")?;

        let new_cursor = response
            .headers()
            .get("x-item-cursor")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        let body: Value = response.json().context("Failed to parse JSON response")?;

        let items = match &body {
            Value::Array(arr) => arr.clone(),
            Value::Object(obj) => {
                // Try common wrapper keys
                if let Some(Value::Array(arr)) = obj.get("items") {
                    arr.clone()
                } else if let Some(Value::Array(arr)) = obj.get("data") {
                    arr.clone()
                } else {
                    vec![body.clone()]
                }
            }
            _ => Vec::new(),
        };

        if items.is_empty() {
            break;
        }

        println!(
            "  Fetched {} items (total: {})",
            items.len(),
            all_items.len() + items.len()
        );
        all_items.extend(items);

        match new_cursor {
            Some(c) if !c.is_empty() => cursor = Some(c),
            _ => break,
        }
    }

    if all_items.is_empty() {
        anyhow::bail!("No items received from API");
    }

    println!("  Total items fetched: {}", all_items.len());

    // Discover all column names across all items
    let mut columns = BTreeSet::new();
    for item in &all_items {
        if let Value::Object(map) = item {
            for key in map.keys() {
                columns.insert(key.clone());
            }
        }
    }

    let headers: Vec<String> = columns
        .into_iter()
        .map(|c| sanitize_column_name(&c))
        .collect();
    let raw_keys: Vec<String> = {
        let mut keys = BTreeSet::new();
        for item in &all_items {
            if let Value::Object(map) = item {
                for key in map.keys() {
                    keys.insert(key.clone());
                }
            }
        }
        keys.into_iter().collect()
    };

    println!("  Found {} columns", headers.len());

    create_table(conn, "Items", &headers)?;

    let mut inserted = 0;
    for item in &all_items {
        if let Value::Object(map) = item {
            let values: Vec<String> = raw_keys
                .iter()
                .map(|key| match map.get(key) {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Number(n)) => n.to_string(),
                    Some(Value::Bool(b)) => b.to_string(),
                    Some(Value::Null) | None => String::new(),
                    Some(other) => other.to_string(),
                })
                .collect();

            if let Err(e) = insert_values(conn, "Items", &headers, &values) {
                eprintln!("  Warning: Failed to insert item: {}", e);
            } else {
                inserted += 1;
            }
        }
    }

    println!("  Successfully inserted {} rows", inserted);
    Ok(())
}

// --- Daily dump mode ---

fn download(url: &str) -> Result<String> {
    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(600))
        .user_agent(concat!("nahrung2sqlite/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let resp = client.get(url).send().context("Dump download failed")?;
    if !resp.status().is_success() {
        anyhow::bail!("Dump download: HTTP {}", resp.status());
    }
    Ok(resp.text()?)
}

/// The monthly dump's GPC attribute columns (`gpc_*`: gluten-free, lactose-free,
/// vegan, organic …), which the daily dump lacks, by GTIN + GLN.
#[derive(Default)]
struct GpcAttributes {
    columns: Vec<String>,
    by_key: std::collections::HashMap<(String, String), Vec<String>>,
}

fn cell_text(cell: &calamine::Data) -> String {
    match cell {
        calamine::Data::Empty => String::new(),
        calamine::Data::String(s) => s.clone(),
        calamine::Data::Float(f) => f.to_string(),
        calamine::Data::Int(i) => i.to_string(),
        calamine::Data::Bool(b) => b.to_string(),
        other => other.to_string(),
    }
}

fn gpc_attributes(xlsx_file: &str) -> Result<GpcAttributes> {
    let mut workbook: Xlsx<_> = open_workbook(xlsx_file).context("Failed to open Excel file")?;
    let sheet = workbook
        .sheet_names()
        .first()
        .cloned()
        .context("Excel file without a sheet")?;
    let range = workbook.worksheet_range(&sheet)?;
    let rows: Vec<_> = range.rows().collect();
    let Some(head) = rows.first() else {
        return Ok(GpcAttributes::default());
    };
    let head: Vec<String> = head.iter().map(cell_text).collect();
    let pos = |n: &str| head.iter().position(|h| h == n);
    let (Some(g), Some(l)) = (pos("GTIN"), pos("GLN")) else {
        anyhow::bail!("{xlsx_file}: no GTIN or GLN column");
    };
    let idx: Vec<usize> = (0..head.len())
        .filter(|&i| head[i].starts_with("gpc_"))
        .collect();
    let mut out = GpcAttributes {
        columns: idx
            .iter()
            .map(|&i| sanitize_column_name(&head[i]))
            .collect(),
        ..Default::default()
    };
    for row in rows.iter().skip(2) {
        let get = |i: usize| row.get(i).map(cell_text).unwrap_or_default();
        let vals: Vec<String> = idx.iter().map(|&i| get(i).trim().to_string()).collect();
        if vals.iter().all(String::is_empty) {
            continue;
        }
        out.by_key
            .insert((gtin_key(&get(g)), get(l).trim().to_string()), vals);
    }
    println!(
        "  {} articles with GPC attributes in {} columns",
        out.by_key.len(),
        out.columns.len()
    );
    Ok(out)
}

fn gtin_key(g: &str) -> String {
    g.trim().trim_start_matches('0').to_string()
}

/// A decimal of the dump («120.000000») without trailing zeros.
fn number(v: &str) -> String {
    let v = v.trim();
    if v.contains('.') {
        v.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        v.to_string()
    }
}

/// «281 GRM» as the monthly dump writes a quantity with its unit.
fn quantity(value: &str, unit: &str) -> String {
    match number(value).as_str() {
        "" | "0" => String::new(),
        v => format!("{v} {}", unit.trim()).trim().to_string(),
    }
}

/// The daily dump as rows of table `Items`, in the columns of the monthly
/// dump (so readers of nahrung.db keep working), then the dump's own fields
/// the monthly one lacks, then the monthly dump's GPC attributes by GTIN + GLN.
fn dump_rows(text: &str, gpc: &GpcAttributes) -> Result<(Vec<String>, Vec<Vec<String>>)> {
    let mut r = csv::ReaderBuilder::new()
        .flexible(true)
        .from_reader(text.trim_start_matches('\u{feff}').as_bytes());
    let head: Vec<String> = r.headers()?.iter().map(str::to_string).collect();
    let col = |n: &str| head.iter().position(|h| h == n);
    let need = |n: &str| col(n).with_context(|| format!("dump without column {n}"));
    let (gtin, gln) = (need("Gtin")?, need("InformationProviderGln")?);
    let mut headers: Vec<String> = [
        "_category",
        "GTIN",
        "GLN",
        "Zielmarkt",
        "Globale_Produktklassifikation__GPC_",
        "Artikelkurzbezeichnung___Sprache",
        "Artikelkurzbezeichnung___Sprache___de",
        "Artikelkurzbezeichnung___Sprache___en",
        "Artikelkurzbezeichnung___Sprache___fr",
        "Artikelkurzbezeichnung___Sprache___it",
        "Markenname",
        "Verfügbarkeit__Startdatum___zeit_",
        "Bruttogewicht___Masseinheit",
        "Nettogewicht___Masseinheit",
        "Firma",
        "Bezeichnung_de",
        "Bezeichnung_fr",
        "Bezeichnung_it",
        "Bezeichnung_en",
        "Nettoinhalt",
        "Letzte_Aenderung",
        "Dump_Datum",
    ]
    .map(str::to_string)
    .to_vec();
    headers.extend(gpc.columns.iter().cloned());
    let mut rows = Vec::new();
    let mut with_gpc = 0;
    for rec in r.records() {
        let rec = rec?;
        let f = |n: &str| {
            col(n)
                .and_then(|i| rec.get(i))
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let (g, l) = (
            rec.get(gtin).unwrap_or("").trim(),
            rec.get(gln).unwrap_or("").trim(),
        );
        let category = match f("Category").as_str() {
            "" => String::new(),
            c => format!("Gdsn3BaseModel::GDSN{c}"),
        };
        let mut row = vec![
            category,
            g.to_string(),
            l.to_string(),
            f("TargetMarketCountryCode"),
            f("GpcCategoryCode"),
            String::new(),
            f("DescriptionShort_DE"),
            f("DescriptionShort_EN"),
            f("DescriptionShort_FR"),
            f("DescriptionShort_IT"),
            f("BrandName"),
            f("StartAvailabilityDate"),
            quantity(
                &f("GrossWeight_Value"),
                &f("GrossWeight_MeasurementUnitCode"),
            ),
            quantity(&f("NetWeight_Value"), &f("NetWeight_MeasurementUnitCode")),
            f("InformationProviderPartyName"),
            f("TradeItemDescription_DE"),
            f("TradeItemDescription_FR"),
            f("TradeItemDescription_IT"),
            f("TradeItemDescription_EN"),
            quantity(&f("NetContent_Value"), &f("NetContent_MeasurementUnitCode")),
            f("LastChangeDateTime"),
            f("Date_Updated_Batch"),
        ];
        match gpc.by_key.get(&(gtin_key(g), l.to_string())) {
            Some(v) => {
                row.extend(v.iter().cloned());
                with_gpc += 1;
            }
            None => row.resize(headers.len(), String::new()),
        }
        rows.push(row);
    }
    if rows.len() < MIN_DUMP_ROWS {
        anyhow::bail!("only {} rows in the dump — nothing written", rows.len());
    }
    println!(
        "  {} rows, {} with GPC attributes from the monthly dump",
        rows.len(),
        with_gpc
    );
    Ok((headers, rows))
}

/// Table `Items` in one transaction.
fn write_items(conn: &Connection, headers: &[String], rows: &[Vec<String>]) -> Result<()> {
    create_table(conn, "Items", headers)?;
    conn.execute_batch("BEGIN")?;
    for row in rows {
        insert_values(conn, "Items", headers, row)?;
    }
    conn.execute_batch("COMMIT")?;
    Ok(())
}

// --- XLSX mode ---

fn fetch_from_xlsx(conn: &Connection, xlsx_file: &str) -> Result<()> {
    let mut workbook: Xlsx<_> = open_workbook(xlsx_file).context("Failed to open Excel file")?;

    for sheet_name in workbook.sheet_names().to_owned() {
        println!("Processing sheet: {}", sheet_name);

        if let Ok(range) = workbook.worksheet_range(&sheet_name) {
            process_sheet(conn, &sheet_name, &range)?;
        }
    }

    Ok(())
}

fn process_sheet(
    conn: &Connection,
    sheet_name: &str,
    range: &calamine::Range<calamine::Data>,
) -> Result<()> {
    let rows: Vec<_> = range.rows().collect();

    if rows.is_empty() {
        println!("  Skipping empty sheet");
        return Ok(());
    }

    let headers: Vec<String> = rows[0]
        .iter()
        .map(|cell| sanitize_column_name(&cell.to_string()))
        .collect();

    if headers.is_empty() {
        println!("  Skipping sheet with no headers");
        return Ok(());
    }

    println!("  Found {} columns", headers.len());

    let table_name = sanitize_table_name(sheet_name);
    create_table(conn, &table_name, &headers)?;

    // Skip header row (index 0) and the second row which is metadata
    let data_rows = &rows[2..];
    println!("  Inserting {} rows", data_rows.len());

    // One transaction per sheet: without it every row is its own commit with
    // a disk sync, and the 30.11.2026 dump (about 98'000 rows) took hours.
    conn.execute_batch("BEGIN")?;
    let mut inserted = 0;
    for (idx, row) in data_rows.iter().enumerate() {
        let values: Vec<String> = row
            .iter()
            .map(|cell| match cell {
                calamine::Data::Empty => String::new(),
                calamine::Data::String(s) => s.clone(),
                calamine::Data::Float(f) => f.to_string(),
                calamine::Data::Int(i) => i.to_string(),
                calamine::Data::Bool(b) => b.to_string(),
                calamine::Data::Error(e) => format!("ERROR: {:?}", e),
                calamine::Data::DateTime(dt) => format!("{}", dt),
                calamine::Data::DateTimeIso(s) => s.clone(),
                calamine::Data::DurationIso(s) => s.clone(),
            })
            .collect();

        let mut padded = values;
        padded.resize(headers.len(), String::new());
        padded.truncate(headers.len());

        if let Err(e) = insert_values(conn, &table_name, &headers, &padded) {
            eprintln!("  Warning: Failed to insert row {}: {}", idx + 3, e);
        } else {
            inserted += 1;
        }
    }
    conn.execute_batch("COMMIT")?;

    println!("  Successfully inserted {} rows", inserted);
    Ok(())
}

// --- Shared helpers ---

fn sanitize_table_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn sanitize_column_name(name: &str) -> String {
    let sanitized: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();

    if sanitized.chars().next().map_or(false, |c| c.is_numeric()) {
        format!("col_{}", sanitized)
    } else if sanitized.is_empty() {
        "col_unnamed".to_string()
    } else {
        sanitized
    }
}

fn create_table(conn: &Connection, table_name: &str, headers: &[String]) -> Result<()> {
    let columns = headers
        .iter()
        .map(|h| format!("\"{}\" TEXT", h))
        .collect::<Vec<_>>()
        .join(", ");

    let sql = format!(
        "CREATE TABLE IF NOT EXISTS \"{}\" ({})",
        table_name, columns
    );
    conn.execute(&sql, params![])
        .context("Failed to create table")?;
    Ok(())
}

fn insert_values(
    conn: &Connection,
    table_name: &str,
    headers: &[String],
    values: &[String],
) -> Result<()> {
    let placeholders = vec!["?"; headers.len()].join(", ");
    let column_names = headers
        .iter()
        .map(|h| format!("\"{}\"", h))
        .collect::<Vec<_>>()
        .join(", ");

    let sql = format!(
        "INSERT INTO \"{}\" ({}) VALUES ({})",
        table_name, column_names, placeholders
    );

    let mut stmt = conn.prepare(&sql)?;
    let params: Vec<&dyn rusqlite::ToSql> =
        values.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
    stmt.execute(&params[..])?;
    Ok(())
}

fn copy_to_remote(file_path: &str) -> Result<()> {
    let remote_user = "zdavatz";
    let remote_host = "65.109.137.20";
    let remote_path = "/var/www/pillbox.oddb.org/";
    let remote_full = format!("{}@{}:{}", remote_user, remote_host, remote_path);

    println!("Executing: scp {} {}", file_path, remote_full);

    // Uploaded under a temporary name and renamed, so nobody downloads half a file.
    let name = Path::new(file_path)
        .file_name()
        .context("no file name")?
        .to_string_lossy()
        .to_string();
    let output = Command::new("scp")
        .args(["-q", "-o", "BatchMode=yes"])
        .arg(file_path)
        .arg(format!("{remote_full}{name}.neu"))
        .output()
        .context("Failed to execute scp command")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("scp failed: {}", stderr);
    }
    let output = Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            &format!("{remote_user}@{remote_host}"),
        ])
        .arg(format!("mv {remote_path}{name}.neu {remote_path}{name}"))
        .output()
        .context("Failed to execute ssh command")?;
    if !output.status.success() {
        anyhow::bail!(
            "rename on the server failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    println!("Successfully copied {} to {}", file_path, remote_full);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dump_row_in_the_columns_of_the_monthly_dump() {
        let mut gpc = GpcAttributes {
            columns: vec!["gpc_gluten_free_claim_20000079".into()],
            ..Default::default()
        };
        gpc.by_key.insert(
            ("7610313399222".into(), "7640114820007".into()),
            vec!["TRUE".into()],
        );
        let head = "Gtin,InformationProviderGln,InformationProviderPartyName,TargetMarketCountryCode,GpcCategoryCode,BrandName,Category,TradeItemDescription_DE,DescriptionShort_DE,NetContent_MeasurementUnitCode,NetContent_Value,GrossWeight_MeasurementUnitCode,GrossWeight_Value,NetWeight_MeasurementUnitCode,NetWeight_Value\n";
        let row = "07610313399222,7640114820007,Bioforce AG,756,10000049,A.Vogel,BaseUnit,Herbamare Umami,Bio Herbamare Umami 250g,GRM,250.000000,GRM,281.000000,GRM,250.000000\n";
        let text = format!("\u{feff}{head}{}", row.repeat(MIN_DUMP_ROWS));
        let (h, rows) = dump_rows(&text, &gpc).unwrap();
        let get = |n: &str| rows[0][h.iter().position(|x| x == n).unwrap()].clone();
        assert_eq!(get("_category"), "Gdsn3BaseModel::GDSNBaseUnit");
        assert_eq!(get("GTIN"), "07610313399222");
        assert_eq!(
            get("Artikelkurzbezeichnung___Sprache___de"),
            "Bio Herbamare Umami 250g"
        );
        assert_eq!(get("Bruttogewicht___Masseinheit"), "281 GRM");
        assert_eq!(get("Nettoinhalt"), "250 GRM");
        assert_eq!(get("Firma"), "Bioforce AG");
        assert_eq!(get("gpc_gluten_free_claim_20000079"), "TRUE");
        assert!(dump_rows(&format!("{head}{row}"), &gpc).is_err());
    }
}
