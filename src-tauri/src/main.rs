#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![recursion_limit = "256"]

use chrono::{SecondsFormat, Utc};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::Manager;

const IVA_RATE: f64 = 0.16;

fn http_client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .connect_timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap_or_else(|_| reqwest::blocking::Client::new())
}

#[derive(Clone)]
struct Session {
    username: String,
    expires_at: i64,
}

struct DbConn(Mutex<Connection>);
struct SessionStore(Mutex<HashMap<String, Session>>);

// ---------- utilidades basicas ----------

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn random_text() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let c = COUNTER.fetch_add(1, Ordering::SeqCst);
    format!("{:x}{:x}{:x}", nanos, c, std::process::id())
}

// Contador que nunca se repite mientras la app esta abierta. Se usa en los ids de
// movimientos: con solo los milisegundos, dos movimientos del mismo producto en el
// mismo milisegundo tenian el mismo id y el segundo borraba al primero del historial.
fn next_seq() -> u64 {
    COUNTER.fetch_add(1, Ordering::SeqCst)
}

fn random_suffix() -> String {
    random_text().chars().rev().take(6).collect()
}

fn clean_text(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn num_of(v: Option<&Value>) -> f64 {
    v.and_then(|x| x.as_f64()).unwrap_or(0.0)
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn not_false(v: Option<&Value>) -> bool {
    !matches!(v, Some(Value::Bool(false)))
}

fn truthy_opt(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Bool(true)))
}

// Identificador interno del usuario para la nube (v0.2.17). En la caja el "usuario" es el
// mismo PIN con el que se entra, asi que nunca debe salir de la caja.
fn new_user_uid() -> String {
    format!("U-{}", random_text())
}

fn is_username(v: &str) -> bool {
    v.len() >= 4 && v.chars().all(|c| c.is_ascii_digit())
}

fn normalize_role(v: &str) -> String {
    let v = v.to_lowercase();
    if ["admin", "encargado", "cajero"].contains(&v.as_str()) {
        v
    } else {
        "cajero".to_string()
    }
}

fn display_or_username(u: &Value) -> String {
    let d = clean_text(u.get("displayName"));
    if !d.is_empty() {
        d
    } else {
        clean_text(u.get("username"))
    }
}

fn first_nonempty(payload: &Value, keys: &[&str]) -> String {
    for k in keys {
        let v = clean_text(payload.get(*k));
        if !v.is_empty() {
            return v;
        }
    }
    String::new()
}

fn slug(value: &str) -> String {
    let mut s = value.trim().to_lowercase();
    for (a, b) in [
        ("á", "a"), ("é", "e"), ("í", "i"), ("ó", "o"), ("ú", "u"),
        ("ü", "u"), ("ñ", "n"),
    ] {
        s = s.replace(a, b);
    }
    let mut out = String::new();
    let mut last_us = false;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_us = false;
        } else if !last_us && !out.is_empty() {
            out.push('_');
            last_us = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    if out.is_empty() {
        format!("item_{}", now_millis())
    } else {
        out
    }
}

fn hash_password(password: &str, salt: &str) -> String {
    let text = format!("{}|{}", salt, password);
    let mut a: u32 = 2166136261;
    let mut b: u32 = 16777619;
    let mut c: u32 = 3735928559;
    let mut d: u32 = 1103547991;
    for (i, ch) in text.encode_utf16().enumerate() {
        let ch = ch as u32;
        let i = i as u32;
        a ^= ch;
        a = a.wrapping_mul(16777619);
        b ^= ch.wrapping_add(i);
        b = b.wrapping_mul(2166136261);
        c = (c ^ ch).wrapping_mul(2654435761);
        d = (d.wrapping_add(ch).wrapping_add(a >> 7)).wrapping_mul(1597334677);
    }
    format!("{:08x}{:08x}{:08x}{:08x}", a, b, c, d)
}

fn iva_parts(gross: f64) -> (f64, f64) {
    let iva = (gross * IVA_RATE * 100.0).round() / 100.0;
    let without = ((gross - iva) * 100.0).round() / 100.0;
    (iva, without)
}

fn is_valid_color(s: &str) -> bool {
    s.len() == 7 && s.starts_with('#') && s[1..].chars().all(|c| c.is_ascii_hexdigit())
}

fn color_or(v: Option<&Value>, fallback: &str) -> String {
    let s = clean_text(v);
    if is_valid_color(&s) {
        s
    } else {
        fallback.to_string()
    }
}

fn clamp(v: f64, lo: f64, hi: f64) -> f64 {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

// ---------- almacenamiento generico (SQLite) ----------

fn list_items(conn: &Connection, store: &str) -> Vec<Value> {
    let mut stmt = match conn.prepare("SELECT data FROM store_data WHERE store = ?1") {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    let rows = match stmt.query_map(params![store], |row| row.get::<_, String>(0)) {
        Ok(r) => r,
        Err(_) => return vec![],
    };
    rows.filter_map(|r| r.ok())
        .filter_map(|s| serde_json::from_str::<Value>(&s).ok())
        .collect()
}

// Registros con "timestamp" dentro de [from, to). Filtra en SQLite para no cargar
// todo el historial (con meses de ventas, cargarlo todo hacia lenta la caja).
// from/to vacios = sin limite por ese lado.
fn list_items_between(conn: &Connection, store: &str, from: &str, to: &str) -> Vec<Value> {
    // Se arma solo con los limites que vengan, para que SQLite use idx_store_data_fecha.
    let mut sql = String::from("SELECT data FROM store_data WHERE store = ?1");
    let mut args: Vec<&dyn rusqlite::ToSql> = vec![&store];
    if !from.is_empty() { sql.push_str(" AND json_extract(data, '$.timestamp') >= ?2"); args.push(&from); }
    if !to.is_empty() { sql.push_str(if from.is_empty() { " AND json_extract(data, '$.timestamp') < ?2" } else { " AND json_extract(data, '$.timestamp') < ?3" }); args.push(&to); }
    let mut stmt = match conn.prepare(&sql) { Ok(s) => s, Err(_) => return vec![] };
    let rows = match stmt.query_map(args.as_slice(), |row| row.get::<_, String>(0)) { Ok(r) => r, Err(_) => return vec![] };
    rows.filter_map(|r| r.ok()).filter_map(|s| serde_json::from_str::<Value>(&s).ok()).collect()
}

// Varias escrituras como una sola: o quedan todas o ninguna (por ejemplo, si se va
// la luz a mitad de una venta no queda inventario descontado sin su venta).
// SAVEPOINT se puede anidar, asi que funciona aunque ya haya una transaccion abierta.
fn all_or_nothing<F: FnOnce() -> Result<(), String>>(conn: &Connection, f: F) -> Result<(), String> {
    conn.execute_batch("SAVEPOINT todo_o_nada").map_err(|e| e.to_string())?;
    match f() {
        Ok(()) => conn.execute_batch("RELEASE todo_o_nada").map_err(|e| e.to_string()),
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK TO todo_o_nada; RELEASE todo_o_nada");
            Err(e)
        }
    }
}

// Codigo de barras normalizado para comparar: sin espacios ni simbolos y sin ceros a
// la izquierda ("0750 100-0" y "7501000" son el mismo codigo).
fn norm_code(code: &str) -> String {
    let t: String = code.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_uppercase();
    t.trim_start_matches('0').to_string()
}

fn get_item(conn: &Connection, store: &str, id: &str) -> Option<Value> {
    let raw: Result<String, _> = conn.query_row(
        "SELECT data FROM store_data WHERE store = ?1 AND id = ?2",
        params![store, id],
        |row| row.get(0),
    );
    raw.ok().and_then(|s| serde_json::from_str(&s).ok())
}

// Ejecuta varias escrituras como una sola: o quedan todas o ninguna.
// (SAVEPOINT se puede anidar, asi que funciona aunque ya haya una transaccion abierta.)
fn in_savepoint<F: FnOnce() -> Result<(), String>>(conn: &Connection, f: F) -> Result<(), String> {
    conn.execute_batch("SAVEPOINT escritura").map_err(|e| e.to_string())?;
    match f() {
        Ok(()) => conn.execute_batch("RELEASE escritura").map_err(|e| e.to_string()),
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK TO escritura; RELEASE escritura");
            Err(e)
        }
    }
}

fn create_item(conn: &Connection, store: &str, id: &str, record: &Value) -> Result<(), String> {
    in_savepoint(conn, || {
        conn.execute(
            "INSERT INTO store_data (store, id, data) VALUES (?1, ?2, ?3)
             ON CONFLICT(store, id) DO UPDATE SET data = excluded.data",
            params![store, id, record.to_string()],
        )
        .map_err(|e| e.to_string())?;
        outbox_enqueue(conn, store, id, None)
    })
}

fn patch_item(conn: &Connection, store: &str, id: &str, patch: &Value) -> Result<(), String> {
    let mut current = get_item(conn, store, id).unwrap_or_else(|| json!({}));
    if let (Value::Object(cur_map), Value::Object(patch_map)) = (&mut current, patch) {
        for (k, v) in patch_map {
            cur_map.insert(k.clone(), v.clone());
        }
    }
    create_item(conn, store, id, &current)
}

fn delete_item(conn: &Connection, store: &str, id: &str) -> Result<(), String> {
    // lo ultimo que se supo del registro viaja a la nube marcado como borrado
    let last = get_item(conn, store, id);
    in_savepoint(conn, || {
        conn.execute(
            "DELETE FROM store_data WHERE store = ?1 AND id = ?2",
            params![store, id],
        )
        .map_err(|e| e.to_string())?;
        outbox_enqueue(conn, store, id, last.as_ref())
    })
}

// ---------- cola de envio a la nube (outbox) ----------
// Cada escritura de los datos que se espejean anota (store, id) aqui, en la misma
// operacion. Al enviar se lee el estado ACTUAL del registro, asi que diez cambios
// sin internet se envian una sola vez. `version` sube con cada cambio: un registro
// solo sale de la cola si no cambio mientras se enviaba.

const SYNC_STORES: [&str; 10] = [
    "products", "sales", "moves", "cash_cuts", "users", "role_permissions",
    // catalogos (v0.2.16): el panel los muestra y los puede editar con ordenes
    "categories", "units", "suppliers", "presentations",
];
const CATALOG_STORES: [(&str, &str); 4] = [
    ("categories", "category"), ("units", "unit"), ("suppliers", "supplier"), ("presentations", "presentation"),
];

fn outbox_enqueue(conn: &Connection, store: &str, id: &str, tombstone: Option<&Value>) -> Result<(), String> {
    if !SYNC_STORES.contains(&store) {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO outbox (store, id, version, tombstone) VALUES (?1, ?2, 1, ?3)
         ON CONFLICT(store, id) DO UPDATE SET version = version + 1, tombstone = excluded.tombstone",
        params![store, id, tombstone.map(|t| t.to_string())],
    )
    .map_err(|e| e.to_string())?;
    wake_cloud_worker(false);
    Ok(())
}

fn outbox_count(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get(0)).unwrap_or(0)
}

// Usuarios creados antes de la v0.2.17: reciben su identificador interno. Solo agrega ese
// dato; el PIN, el nombre, el rol y la contrasena no cambian.
fn assign_user_uids(conn: &Connection) -> Result<(), String> {
    for u in list_items(conn, "users") {
        if clean_text(u.get("uid")).is_empty() {
            let username = clean_text(u.get("username"));
            if username.is_empty() { continue; }
            patch_item(conn, "users", &username, &json!({"uid": new_user_uid()}))?;
        }
    }
    Ok(())
}

// Cajas que ya hicieron su carga inicial antes de la v0.2.16: suben sus catalogos una vez.
// Solo LEE los catalogos; no cambia ninguno.
fn outbox_enqueue_catalogs(conn: &Connection) -> Result<(), String> {
    conn.execute(
        "INSERT INTO outbox (store, id, version) SELECT store, id, 1 FROM store_data
         WHERE store IN ('categories','units','suppliers','presentations') ON CONFLICT(store, id) DO NOTHING",
        [],
    )
    .map_err(|e| e.to_string())?;
    wake_cloud_worker(false);
    Ok(())
}

// Carga inicial: encola todo lo que hay. Solo LEE los datos; no cambia ninguno.
fn outbox_enqueue_all(conn: &Connection) -> Result<(), String> {
    let stores = SYNC_STORES.iter().map(|s| format!("'{}'", s)).collect::<Vec<_>>().join(",");
    conn.execute(
        &format!(
            "INSERT INTO outbox (store, id, version) SELECT store, id, 1 FROM store_data
             WHERE store IN ({}) ON CONFLICT(store, id) DO NOTHING",
            stores
        ),
        [],
    )
    .map_err(|e| e.to_string())?;
    // los permisos van aunque nunca se hayan guardado (asi el panel ve los de fabrica)
    conn.execute(
        "INSERT INTO outbox (store, id, version) VALUES ('role_permissions', 'current', 1) ON CONFLICT(store, id) DO NOTHING",
        [],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

// ---------- configuracion (settings) ----------

fn normalize_settings(source: &Value) -> Value {
    let mut out = normalize_base_settings(source);
    add_print_settings(source, &mut out);
    out
}

fn normalize_base_settings(source: &Value) -> Value {
    let g = |k: &str| source.get(k);
    let text_or = |k: &str, fallback: &str| {
        let s = clean_text(g(k));
        if s.is_empty() { fallback.to_string() } else { s }
    };
    let font_or = |k: &str, fallback: &str| {
        let s = clean_text(g(k));
        let allowed = ["Arial", "Courier New", "Tahoma", "Verdana"];
        if allowed.contains(&s.as_str()) { s } else { fallback.to_string() }
    };
    let theme = { let t = clean_text(g("theme")).to_lowercase(); if ["tienda", "farmacia", "cafeteria", "personalizado"].contains(&t.as_str()) { t } else { String::new() } };
    json!({
        "storeTitle": text_or("storeTitle", "Tienda de Conveniencia"),
        "storeSubtitle": text_or("storeSubtitle", "Venta, entradas, salidas, mermas, conteos y reportes"),
        "authTitle": text_or("authTitle", "Acceso a tienda"),
        "authHelp": text_or("authHelp", "Ingresa con tu usuario de tienda."),
        "showAuthHelp": not_false(g("showAuthHelp")),
        "accessFontSize": clamp(if g("accessFontSize").is_some() { num_of(g("accessFontSize")) } else { 16.0 }, 14.0, 24.0),
        "accent": color_or(g("accent"), "#125f56"),
        "accent2": color_or(g("accent2"), "#cf7f2a"),
        "blue": color_or(g("blue"), "#276b9f"),
        "green": color_or(g("green"), "#317448"),
        "danger": color_or(g("danger"), "#bd4438"),
        "bg": color_or(g("bg"), "#f2f4f1"),
        "panel": color_or(g("panel"), "#fffefb"),
        "soft": color_or(g("soft"), "#f8f1e7"),
        // v0.2.26: tema de color elegido (vacio = la caja nunca eligio; la pantalla decide segun la licencia)
        "theme": theme,
        "confirmPayLabel": text_or("confirmPayLabel", "Cobrar"),
        "ticketTitle": text_or("ticketTitle", "Ticket de venta"),
        "ticketFooter": text_or("ticketFooter", "Gracias por su compra"),
        "ticketTaxLabel": text_or("ticketTaxLabel", "IVA 16%"),
        "ticketShowStore": not_false(g("ticketShowStore")),
        "ticketShowDate": not_false(g("ticketShowDate")),
        "ticketShowCashier": not_false(g("ticketShowCashier")),
        "ticketShowPayment": not_false(g("ticketShowPayment")),
        "ticketShowSku": not_false(g("ticketShowSku")),
        "ticketShowIva": not_false(g("ticketShowIva")),
        "ticketShowLogo": truthy_opt(g("ticketShowLogo")),
        "ticketLogoData": ({ let s = clean_text(g("ticketLogoData")); if s.len() > 250000 { s[..250000].to_string() } else { s } }),
        "ticketFontFamily": font_or("ticketFontFamily", "Arial"),
        "ticketFontSize": clamp(if g("ticketFontSize").is_some() { num_of(g("ticketFontSize")) } else { 11.0 }, 9.0, 18.0),
        "ticketBold": truthy_opt(g("ticketBold")),
        "ticketAutoPrint": truthy_opt(g("ticketAutoPrint")),
        "ticketPreviewBeforePrint": not_false(g("ticketPreviewBeforePrint")),
        "ticketShowReceiptDialog": not_false(g("ticketShowReceiptDialog")),
        // v0.2.24: la ventana "Venta cerrada" ya no sale salvo que se pida (antes: ticketShowReceiptDialog)
        "closedSaleDialog": truthy_opt(g("closedSaleDialog")),
        "cashCutTitle": text_or("cashCutTitle", "Corte de caja"),
        "cashCutFooter": text_or("cashCutFooter", "Corte generado por el sistema"),
        "cashCutFontFamily": font_or("cashCutFontFamily", "Arial"),
        "cashCutFontSize": clamp(if g("cashCutFontSize").is_some() { num_of(g("cashCutFontSize")) } else { 11.0 }, 9.0, 18.0),
        "cashCutBold": not_false(g("cashCutBold")),
        "cashCutShowLogo": truthy_opt(g("cashCutShowLogo")),
        "cashCutShowProducts": not_false(g("cashCutShowProducts")),
        "cashCutShowPayments": not_false(g("cashCutShowPayments")),
        "cashCutGroupBy": ({ let v = clean_text(g("cashCutGroupBy")); if ["normal","categoria","proveedor"].contains(&v.as_str()) { v } else { "normal".to_string() } }),
        "ticketPaperWidth": ({ let v = clean_text(g("ticketPaperWidth")); if v == "58" { v } else { "80".to_string() } }),
        "ticketCompactMode": truthy_opt(g("ticketCompactMode")),
        "ticketLineSpacing": ({ let v = clean_text(g("ticketLineSpacing")); if ["tight","normal","wide"].contains(&v.as_str()) { v } else { "normal".to_string() } }),
        "cashCutLineSpacing": ({ let v = clean_text(g("cashCutLineSpacing")); if ["tight","normal","wide"].contains(&v.as_str()) { v } else { "normal".to_string() } }),
        "cashCutShowName": not_false(g("cashCutShowName")),
        "cashCutShowBarcode": not_false(g("cashCutShowBarcode")),
        "cashCutShowUnit": truthy_opt(g("cashCutShowUnit")),
        "cashCutShowSupplier": truthy_opt(g("cashCutShowSupplier")),
        "enabledPaymentMethods": ({
            let epm = g("enabledPaymentMethods");
            let get_flag = |key: &str| -> bool {
                epm.and_then(|m| m.get(key)).and_then(|v| v.as_bool()).unwrap_or(true)
            };
            let mut efectivo = get_flag("Efectivo");
            let tarjeta = get_flag("Tarjeta");
            let transferencia = get_flag("Transferencia");
            if !efectivo && !tarjeta && !transferencia { efectivo = true; }
            json!({"Efectivo": efectivo, "Tarjeta": tarjeta, "Transferencia": transferencia})
        })
    })
}

// v0.2.13: impresión unificada para los 3 tickets (venta, Corte X y Corte Z).
// Si la tienda nunca guardó estas opciones, se derivan de las que ya tenía
// (58 mm -> 57 mm, compacto, casillas, títulos y pies): nada se pierde.
fn add_print_settings(source: &Value, out: &mut Value) {
    let g = |k: &str| source.get(k);
    let flag = |k: &str, default: bool| match g(k) { Some(Value::Bool(b)) => *b, _ => default };
    let text = |k: &str, default: String| { let t = clean_text(g(k)); if t.is_empty() { default } else { t.chars().take(300).collect() } };
    let paper = { let v = clean_text(g("printPaperWidth")); if v == "57" || v == "80" { v } else if clean_text(g("ticketPaperWidth")) == "58" { "57".to_string() } else { "80".to_string() } };
    out["printPaperWidth"] = json!(paper);
    out["printCompact"] = json!(flag("printCompact", truthy_opt(g("ticketCompactMode"))));
    let ff = clean_text(g("printFontFamily"));
    out["printFontFamily"] = if ["Arial", "Courier New", "Tahoma", "Verdana"].contains(&ff.as_str()) { json!(ff) } else { out["ticketFontFamily"].clone() };
    out["printFontSize"] = if g("printFontSize").is_some() { json!(clamp(num_of(g("printFontSize")), 8.0, 18.0)) } else { out["ticketFontSize"].clone() };
    let ls = clean_text(g("printLineSpacing"));
    out["printLineSpacing"] = if ["tight", "normal", "wide"].contains(&ls.as_str()) { json!(ls) } else { out["ticketLineSpacing"].clone() };
    out["printBold"] = json!(flag("printBold", truthy_opt(g("ticketBold"))));
    let compact = truthy_opt(g("ticketCompactMode"));
    let sale_defaults = [
        ("ShowLogo", truthy_opt(g("ticketShowLogo"))), ("ShowStore", not_false(g("ticketShowStore"))),
        ("ShowTitle", !compact), ("ShowDate", not_false(g("ticketShowDate"))),
        ("ShowCashier", not_false(g("ticketShowCashier"))), ("ShowPayments", not_false(g("ticketShowPayment"))),
        ("ShowProducts", true), ("ShowBarcode", not_false(g("ticketShowSku"))),
        ("ShowIva", not_false(g("ticketShowIva"))), ("ShowFooter", true),
    ];
    let cut_defaults = [
        ("ShowLogo", truthy_opt(g("cashCutShowLogo"))), ("ShowStore", true), ("ShowTitle", true), ("ShowDate", true),
        ("ShowCashier", true), ("ShowPayments", not_false(g("cashCutShowPayments"))),
        ("ShowProducts", not_false(g("cashCutShowProducts"))), ("ShowBarcode", not_false(g("cashCutShowBarcode"))),
        ("ShowIva", false), ("ShowFooter", true),
    ];
    for (k, d) in sale_defaults.iter() { let key = format!("sale{}", k); out[key.as_str()] = json!(flag(&key, *d)); }
    for doc in ["cutX", "cutZ"] {
        for (k, d) in cut_defaults.iter() { let key = format!("{}{}", doc, k); out[key.as_str()] = json!(flag(&key, *d)); }
    }
    let cut_title = clean_text(out.get("cashCutTitle"));
    let cut_footer = clean_text(out.get("cashCutFooter"));
    out["saleTitle"] = json!(text("saleTitle", clean_text(out.get("ticketTitle"))));
    out["saleFooter"] = json!(text("saleFooter", clean_text(out.get("ticketFooter"))));
    out["cutXTitle"] = json!(text("cutXTitle", format!("{} · Corte X", cut_title)));
    out["cutZTitle"] = json!(text("cutZTitle", format!("{} · Corte Z", cut_title)));
    out["cutXFooter"] = json!(text("cutXFooter", cut_footer.clone()));
    out["cutZFooter"] = json!(text("cutZFooter", cut_footer));
}

fn default_settings() -> Value {
    normalize_settings(&json!({}))
}

fn read_settings(conn: &Connection) -> Value {
    let rows = list_items(conn, "settings");
    if let Some(row) = rows.iter().find(|r| clean_text(r.get("key")) == "app") {
        if let Some(val_str) = row.get("value").and_then(|v| v.as_str()) {
            if let Ok(parsed) = serde_json::from_str::<Value>(val_str) {
                return normalize_settings(&parsed);
            }
        }
    }
    default_settings()
}

// ---------- usuarios y sesiones ----------

fn public_user(u: &Value) -> Value {
    json!({
        "username": clean_text(u.get("username")),
        "displayName": clean_text(u.get("displayName")),
        "role": clean_text(u.get("role")),
        "active": not_false(u.get("active")),
        "createdAt": clean_text(u.get("createdAt")),
        "lastLogin": clean_text(u.get("lastLogin")),
    })
}

fn create_user_record(conn: &Connection, input: &Value, role_fallback: &str) -> Result<Value, String> {
    let username = {
        let a = clean_text(input.get("loginCode"));
        if !a.is_empty() { a } else { clean_text(input.get("username")) }
    };
    let password = clean_text(input.get("password"));
    if !is_username(&username) {
        return Err("El usuario debe tener al menos 4 digitos numericos".into());
    }
    if password.len() < 4 {
        return Err("La contrasena debe tener al menos 4 caracteres".into());
    }
    let users = list_items(conn, "users");
    if users.iter().any(|u| clean_text(u.get("username")) == username) {
        return Err("Ese usuario ya existe".into());
    }
    let salt = random_text();
    let display_name = { let d = clean_text(input.get("displayName")); if d.is_empty() { username.clone() } else { d } };
    let role = { let r = clean_text(input.get("role")); if r.is_empty() { role_fallback.to_string() } else { r } };
    let active = input.get("active").map(truthy).unwrap_or(true);
    let record = json!({
        "username": username,
        "displayName": display_name,
        "passwordHash": hash_password(&password, &salt),
        "salt": salt,
        "role": normalize_role(&role),
        "pin": "",
        "uid": new_user_uid(),
        "active": active,
        "createdAt": now_iso(),
        "lastLogin": ""
    });
    create_item(conn, "users", &username, &record)?;
    Ok(public_user(&record))
}

fn current_user(
    required: bool,
    conn: &Connection,
    sessions: &mut HashMap<String, Session>,
    token: &str,
) -> Result<Option<Value>, String> {
    let now = now_millis();
    let sess = sessions.get(token).cloned();
    let sess = match sess {
        Some(s) if s.expires_at >= now => s,
        _ => {
            if required { return Err("Sesion expirada".into()); }
            return Ok(None);
        }
    };
    let users = list_items(conn, "users");
    let user = users.into_iter().find(|u| {
        clean_text(u.get("username")) == sess.username && not_false(u.get("active"))
    });
    let user = match user {
        Some(u) => u,
        None => {
            if required { return Err("Usuario inactivo".into()); }
            return Ok(None);
        }
    };
    sessions.insert(
        token.to_string(),
        Session { username: sess.username, expires_at: now + 1000 * 60 * 60 * 14 },
    );
    Ok(Some(user))
}

fn assert_role(user: &Value, roles: &[&str]) -> Result<(), String> {
    let role = clean_text(user.get("role"));
    if roles.contains(&role.as_str()) { Ok(()) } else { Err("No autorizado".into()) }
}

// ---------- permisos configurables por rol ----------
// admin siempre tiene todo. La gestion de usuarios y el cobro (checkout) quedan
// fijos por seguridad y no son configurables desde aqui.
const PERM_KEYS: [&str; 6] = ["settings", "catalogs", "products", "movements", "counts", "cashcut"];
const PERM_ROLES: [&str; 2] = ["encargado", "cajero"];

fn default_role_permission(role: &str, key: &str) -> bool {
    match (role, key) {
        ("cajero", "cashcut") => true,
        ("cajero", _) => false,
        ("encargado", _) => true,
        _ => false,
    }
}

fn read_role_permissions(conn: &Connection) -> Value {
    let stored = get_item(conn, "role_permissions", "current").unwrap_or_else(|| json!({}));
    let mut out = serde_json::Map::new();
    for role in PERM_ROLES {
        let mut role_map = serde_json::Map::new();
        for key in PERM_KEYS {
            let stored_val = stored.get(role).and_then(|r| r.get(key)).and_then(|v| v.as_bool());
            let val = stored_val.unwrap_or_else(|| default_role_permission(role, key));
            role_map.insert(key.to_string(), json!(val));
        }
        out.insert(role.to_string(), Value::Object(role_map));
    }
    Value::Object(out)
}

fn has_permission(perms: &Value, role: &str, key: &str) -> bool {
    perms.get(role).and_then(|r| r.get(key)).and_then(|v| v.as_bool())
        .unwrap_or_else(|| default_role_permission(role, key))
}

fn assert_permission(conn: &Connection, user: &Value, key: &str) -> Result<(), String> {
    let role = clean_text(user.get("role"));
    if role == "admin" { return Ok(()); }
    let perms = read_role_permissions(conn);
    if has_permission(&perms, &role, key) {
        Ok(())
    } else {
        Err("No autorizado. Pide a un administrador que active este permiso para tu rol en Configuracion > Permisos.".into())
    }
}

fn op_save_role_permissions(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    assert_role(&user, &["admin"])?;
    let input = payload.get("permissions").cloned().unwrap_or_else(|| json!({}));
    let mut out = serde_json::Map::new();
    for role in PERM_ROLES {
        let mut role_map = serde_json::Map::new();
        for key in PERM_KEYS {
            let val = input.get(role).and_then(|r| r.get(key)).map(truthy)
                .unwrap_or_else(|| default_role_permission(role, key));
            role_map.insert(key.to_string(), json!(val));
        }
        out.insert(role.to_string(), Value::Object(role_map));
    }
    let record = Value::Object(out);
    create_item(conn, "role_permissions", "current", &record)?;
    Ok(json!({"ok": true, "permissions": record}))
}

fn verify_supervisor(conn: &Connection, input: &Value) -> Result<Value, String> {
    let code = first_nonempty(input, &["code", "loginCode", "pin"]);
    let username = { let u = clean_text(input.get("username")); if !u.is_empty() { u } else { code.clone() } };
    let password = { let p = clean_text(input.get("password")); if !p.is_empty() { p } else { code.clone() } };
    let users = list_items(conn, "users");
    let mut user = users.iter().find(|u| clean_text(u.get("username")) == username && not_false(u.get("active"))).cloned();
    let ok = user.as_ref().map(|u| {
        hash_password(&password, &clean_text(u.get("salt"))) == clean_text(u.get("passwordHash"))
    }).unwrap_or(false);
    if !ok {
        let single_key = if !code.is_empty() { code.clone() }
            else if !username.is_empty() && username == password { username.clone() }
            else { String::new() };
        let matches: Vec<Value> = if !single_key.is_empty() {
            users.iter().filter(|u| {
                not_false(u.get("active")) && hash_password(&single_key, &clean_text(u.get("salt"))) == clean_text(u.get("passwordHash"))
            }).cloned().collect()
        } else { vec![] };
        user = if matches.len() == 1 { Some(matches[0].clone()) } else { None };
    }
    let user = user.ok_or_else(|| "Permiso superior incorrecto".to_string())?;
    let role = clean_text(user.get("role"));
    if !["admin", "encargado"].contains(&role.as_str()) {
        return Err("Ese usuario no tiene permiso superior".into());
    }
    Ok(user)
}

// ---------- actualizacion propia (reemplaza el updater basico de Tauri) ----------

const APP_UPDATE_MANIFEST_URL: &str = "https://github.com/Thefredy85/TiendaPOS/releases/latest/download/latest.json";

fn parse_version(v: &str) -> (u32, u32, u32) {
    let mut parts = v.trim().split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

fn is_newer(candidate: &str, current: &str) -> bool {
    parse_version(candidate) > parse_version(current)
}

#[tauri::command]
fn check_for_update(app: tauri::AppHandle) -> Value {
    let current_version = app.package_info().version.to_string();
    let resp = match http_client().get(APP_UPDATE_MANIFEST_URL).send() {
        Ok(r) => r,
        Err(e) => return json!({"ok": false, "error": e.to_string()}),
    };
    let manifest: Value = match resp.json() {
        Ok(v) => v,
        Err(e) => return json!({"ok": false, "error": e.to_string()}),
    };
    let latest_version = clean_text(manifest.get("version"));
    let notes = clean_text(manifest.get("notes"));
    let url = manifest
        .get("platforms")
        .and_then(|p| p.get("windows-x86_64"))
        .and_then(|w| w.get("url"))
        .and_then(|u| u.as_str())
        .unwrap_or("")
        .to_string();
    let available = !latest_version.is_empty() && is_newer(&latest_version, &current_version);
    json!({
        "ok": true,
        "available": available,
        "currentVersion": current_version,
        "latestVersion": latest_version,
        "url": url,
        "notes": notes
    })
}

#[tauri::command]
fn exit_app() {
    std::process::exit(0);
}

#[tauri::command]
fn download_and_launch_update(url: String) -> Result<(), String> {
    if url.is_empty() {
        return Err("No hay una URL de actualizacion valida".into());
    }
    let download_client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(180))
        .connect_timeout(std::time::Duration::from_secs(8))
        .build()
        .map_err(|e| e.to_string())?;
    let response = download_client
        .get(&url)
        .send()
        .map_err(|e| format!("No se pudo descargar la actualizacion: {}", e))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!(
            "El servidor de actualizaciones respondio con un error ({}). No se descargo ni se instalo nada; intenta de nuevo mas tarde o avisa que revisen la publicacion de la nueva version.",
            status.as_u16()
        ));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();
    if content_type.contains("text/html") || content_type.contains("application/json") {
        return Err("La respuesta del servidor no es un instalador valido (parece una pagina de error). No se instalo nada.".into());
    }
    let bytes = response
        .bytes()
        .map_err(|e| format!("No se pudo leer la actualizacion descargada: {}", e))?;
    const MIN_INSTALLER_BYTES: usize = 1_000_000; // un instalador real siempre pesa varios MB
    if bytes.len() < MIN_INSTALLER_BYTES {
        return Err(format!(
            "El archivo descargado es demasiado pequeno para ser el instalador real ({} bytes). No se instalo nada por seguridad.",
            bytes.len()
        ));
    }
    // Un .exe de Windows valido siempre inicia con la firma "MZ". Si el archivo
    // descargado no la tiene, es basura (una pagina, una redireccion mal resuelta,
    // una descarga truncada, etc.) y jamas debe ejecutarse.
    if bytes.len() < 2 || &bytes[0..2] != b"MZ" {
        return Err(
            "El archivo descargado no tiene el formato de un instalador de Windows valido. No se instalo nada por seguridad; intenta de nuevo mas tarde o avisa que revisen la publicacion de la nueva version.".into(),
        );
    }
    // El nombre local NUNCA se toma de la URL: un espacio, acento o caracter mal
    // codificado en el nombre del archivo remoto (p. ej. "%20") puede guardar el
    // instalador con un nombre corrupto que Windows no reconoce como ejecutable
    // valido. Usamos siempre un nombre fijo y seguro.
    let mut path = std::env::temp_dir();
    path.push("TiendaPOS_Actualizacion.exe");
    std::fs::write(&path, &bytes).map_err(|e| format!("No se pudo guardar el instalador: {}", e))?;
    std::process::Command::new(&path)
        .spawn()
        .map_err(|e| format!("No se pudo abrir el instalador: {}", e))?;
    std::process::exit(0);
}

// ---------- licencia / suscripcion ----------

fn get_or_create_license_key(conn: &Connection) -> String {
    if let Some(row) = get_item(conn, "license", "local") {
        let existing = clean_text(row.get("licenseKey"));
        if !existing.is_empty() {
            return existing;
        }
    }
    let raw = random_text();
    let key = format!("TP-{}", raw.chars().take(8).collect::<String>().to_uppercase());
    create_item(
        conn,
        "license",
        "local",
        &json!({"licenseKey": key, "lastStatus": "desconocido", "lastOkIso": ""}),
    )
    .ok();
    key
}

// ---------- licencia mensual (v0.2.14) ----------
// La nube manda la licencia FIRMADA (Edge Function "licencia", Ed25519). La app solo
// confia en lo que pasa la firma con la llave publica de abajo: editar la base local no
// sirve. Sin licencia firmada (negocio sin licencia definida, caja pendiente o sin
// internet desde la instalacion) NUNCA se bloquea. Bloquear nunca borra ni cambia
// ventas, inventario ni productos: solo impide vender y hacer cambios.

const LICENSE_PUBLIC_KEY_B64: &str = "owfgrcVavzb9Va6yLlX4Hh5YRFJQeuYFsFzkcBbcmT8=";
const LICENSE_FN_URL: &str = "https://qizccncdyhzxeltwzjni.supabase.co/functions/v1/licencia";
const LICENSE_WARN_DAYS: i64 = 3;
const LICENSE_OFFLINE_GRACE_DAYS: i64 = 3;
const LICENSE_UNLOCK_DAYS: i64 = 7;
const LICENSE_REFRESH_SECS: i64 = 600;

// Operaciones que se detienen con el servicio suspendido. Se siguen permitiendo:
// entrar, consultar (data, historial, diagnostico), el Corte X/Z y el codigo de desbloqueo.
const BLOCKED_WHEN_SUSPENDED: [&str; 15] = [
    "checkout", "open_cash_register", "save_product", "delete_product", "movement", "delete_movement",
    "count", "save_catalog", "delete_catalog", "cancel_sale", "save_user", "delete_user",
    "save_settings", "save_role_permissions", "sync_batch",
];

// Version de la app (la de tauri.conf.json, la misma que publica el actualizador).
fn app_version() -> String {
    static CONF: &str = include_str!("../tauri.conf.json");
    serde_json::from_str::<Value>(CONF).ok()
        .and_then(|v| v.get("package").and_then(|p| p.get("version")).and_then(|x| x.as_str()).map(String::from))
        .unwrap_or_default()
}

#[cfg(test)]
static TEST_LICENSE_KEY: Mutex<Option<[u8; 32]>> = Mutex::new(None);

fn license_verifying_key() -> Option<ed25519_dalek::VerifyingKey> {
    #[cfg(test)]
    {
        if let Some(k) = *TEST_LICENSE_KEY.lock().unwrap() {
            return ed25519_dalek::VerifyingKey::from_bytes(&k).ok();
        }
    }
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD.decode(LICENSE_PUBLIC_KEY_B64).ok()?;
    let arr: [u8; 32] = bytes.try_into().ok()?;
    ed25519_dalek::VerifyingKey::from_bytes(&arr).ok()
}

// Devuelve la licencia solo si la firma coincide con esos bytes exactos.
fn verify_license(payload: &str, signature_b64: &str) -> Option<Value> {
    use base64::Engine;
    let key = license_verifying_key()?;
    let sig_bytes = base64::engine::general_purpose::STANDARD.decode(signature_b64.trim()).ok()?;
    let sig = ed25519_dalek::Signature::from_slice(&sig_bytes).ok()?;
    key.verify_strict(payload.as_bytes(), &sig).ok()?;
    serde_json::from_str(payload).ok()
}

// Guarda la licencia que manda la nube, solo si su firma es valida.
fn store_signed_license(conn: &Connection, payload: &str, signature: &str) -> Result<Value, String> {
    let lic = verify_license(payload, signature).ok_or("La licencia recibida no tiene una firma valida")?;
    create_item(conn, "license", "signed", &json!({"payload": payload, "signature": signature, "receivedAt": now_iso()}))?;
    note_clock(conn, &clean_text(lic.get("server_time")));
    Ok(lic)
}

fn parse_instant(iso: &str) -> Option<chrono::DateTime<Utc>> {
    chrono::DateTime::parse_from_rfc3339(iso.trim()).ok().map(|d| d.with_timezone(&Utc))
}

fn parse_day(s: &str) -> Option<chrono::NaiveDate> {
    chrono::NaiveDate::parse_from_str(s.trim().get(..10).unwrap_or(""), "%Y-%m-%d").ok()
}

// Hora mas reciente que se ha visto (de la PC o del servidor).
fn note_clock(conn: &Connection, iso: &str) {
    let Some(t) = parse_instant(iso) else { return };
    let seen = get_item(conn, "license", "clock").and_then(|c| parse_instant(&clean_text(c.get("maxSeen"))));
    if seen.map(|m| t > m + chrono::Duration::seconds(60)).unwrap_or(true) {
        create_item(conn, "license", "clock", &json!({"maxSeen": t.to_rfc3339_opts(SecondsFormat::Millis, true)})).ok();
    }
}

// "Ahora" a prueba de relojes atrasados: si la PC marca mas de una hora antes de la
// hora mas reciente ya vista, se usa esa (atrasar el reloj no evita el corte).
fn effective_now(conn: &Connection) -> (chrono::DateTime<Utc>, bool) {
    let now = Utc::now();
    let seen = get_item(conn, "license", "clock").and_then(|c| parse_instant(&clean_text(c.get("maxSeen"))));
    match seen {
        Some(m) if now < m - chrono::Duration::hours(1) => (m, true),
        _ => {
            note_clock(conn, &now.to_rfc3339_opts(SecondsFormat::Millis, true));
            (now, false)
        }
    }
}

fn day_text(d: chrono::NaiveDate) -> String {
    d.format("%d/%m/%Y").to_string()
}

// Estado de la licencia en un instante dado (separado para poder probarlo).
fn license_status_at(conn: &Connection, now: chrono::DateTime<Utc>, version: &str) -> Value {
    let license_key = clean_text(get_item(conn, "license", "local").as_ref().and_then(|r| r.get("licenseKey")));
    let signed = get_item(conn, "license", "signed");
    let lic = signed.as_ref().and_then(|s| verify_license(&clean_text(s.get("payload")), &clean_text(s.get("signature"))));
    let base = |state: &str, blocked: bool, message: String| json!({
        "ok": true, "licenseKey": license_key, "state": state, "blocked": blocked, "message": message
    });
    let Some(lic) = lic else { return base("sin_licencia", false, String::new()) };
    let contact = clean_text(lic.get("contact"));
    let enforce = truthy_opt(lic.get("enforce"));
    let today = now.with_timezone(&chrono::Local).date_naive();
    let mut out = base("ok", false, String::new());
    out["contact"] = json!(contact);
    out["enforce"] = json!(enforce);

    if truthy_opt(lic.get("has_license")) {
        if let Some(paid_until) = parse_day(&clean_text(lic.get("paid_until"))) {
            let unlock_until = get_item(conn, "license", "unlock").and_then(|u| parse_day(&clean_text(u.get("until"))));
            let effective = match unlock_until { Some(u) if u > paid_until => u, _ => paid_until };
            let days_left = (effective - today).num_days();
            out["paidUntil"] = json!(paid_until.format("%Y-%m-%d").to_string());
            out["cutDay"] = lic.get("cut_day").cloned().unwrap_or(Value::Null);
            out["amount"] = json!(num_of(lic.get("monthly_amount")));
            out["daysLeft"] = json!(days_left);
            if let Some(u) = unlock_until { out["unlockedUntil"] = json!(u.format("%Y-%m-%d").to_string()); }
            if days_left <= 0 {
                // La ultima vez que se pudo comprobar con la nube fue ANTES del corte:
                // puede que ya hayan pagado y simplemente no haya internet.
                let checked_day = signed.as_ref().and_then(|s| parse_instant(&clean_text(s.get("receivedAt"))))
                    .map(|t| t.with_timezone(&chrono::Local).date_naive());
                let unchecked_since_cut = checked_day.map(|d| d < effective).unwrap_or(true);
                let since_cut = (today - effective).num_days();
                if !enforce {
                    out["state"] = json!("vencido");
                    out["message"] = json!(format!("El servicio venció el {}. Realiza tu pago para evitar la suspensión.", day_text(effective)));
                } else if unchecked_since_cut && since_cut < LICENSE_OFFLINE_GRACE_DAYS {
                    out["state"] = json!("gracia");
                    out["message"] = json!(format!("No se ha podido confirmar el pago porque no hay internet. Quedan {} día(s) antes de la suspensión.", LICENSE_OFFLINE_GRACE_DAYS - since_cut));
                } else {
                    out["state"] = json!("bloqueado");
                    out["blocked"] = json!(true);
                    out["message"] = json!("Servicio suspendido por falta de pago.");
                }
            } else if days_left <= LICENSE_WARN_DAYS {
                out["state"] = json!("aviso");
                out["message"] = json!(format!("Tu servicio vence el {} (en {} día(s)).", day_text(effective), days_left));
            }
        }
    }

    // Version minima: 7 dias de aviso y despues el mismo bloqueo (solo con el bloqueo encendido).
    let min_version = clean_text(lic.get("min_version"));
    if !min_version.is_empty() && is_newer(&min_version, version) && out["blocked"] != json!(true) {
        out["minVersion"] = json!(min_version);
        let deadline = parse_instant(&clean_text(lic.get("min_version_deadline")));
        let past = deadline.map(|d| now >= d).unwrap_or(false);
        if past && enforce {
            out["state"] = json!("bloqueado");
            out["blocked"] = json!(true);
            out["message"] = json!(format!("Esta versión de la app ({}) ya no es válida. Pulsa Actualizar para seguir vendiendo.", version));
        } else if out["state"] == json!("ok") {
            out["state"] = json!("aviso_version");
            out["message"] = json!(match deadline {
                Some(d) => format!("Actualiza la app antes del {}: esta versión dejará de ser válida.", day_text(d.with_timezone(&chrono::Local).date_naive())),
                None => "Actualiza la app: esta versión dejará de ser válida.".to_string(),
            });
        }
    }
    out
}

fn license_status(conn: &Connection) -> Value {
    let (now, clock_back) = effective_now(conn);
    let mut st = license_status_at(conn, now, &app_version());
    st["clockBack"] = json!(clock_back);
    st
}

fn ensure_not_blocked(conn: &Connection) -> Result<(), String> {
    let st = license_status(conn);
    if st["blocked"] == json!(true) {
        let contact = clean_text(st.get("contact"));
        return Err(format!("BLOQUEO: {}{}", clean_text(st.get("message")), if contact.is_empty() { String::new() } else { format!(" {}", contact) }));
    }
    Ok(())
}

// Codigo de desbloqueo por telefono: 8 caracteres = HMAC-SHA256(secreto del negocio,
// "licencia|AAAA-MM-DD"), igual que private.unlock_code en Supabase. Vale el dia en que
// se genera (y el anterior o siguiente, por zonas horarias) y da 7 dias de uso.
fn unlock_code_for(license_key: &str, secret: &str, day: chrono::NaiveDate) -> String {
    use hmac::{Hmac, Mac};
    let mut mac = <Hmac<sha2::Sha256> as Mac>::new_from_slice(secret.as_bytes()).expect("hmac acepta cualquier llave");
    mac.update(format!("{}|{}", license_key, day.format("%Y-%m-%d")).as_bytes());
    mac.finalize().into_bytes().iter().map(|b| format!("{:02X}", b)).collect::<String>()[..8].to_string()
}

fn op_apply_unlock_code(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    let code: String = clean_text(payload.get("code")).chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_uppercase();
    let signed = get_item(conn, "license", "signed").ok_or("Esta caja todavía no ha recibido su licencia")?;
    let lic = verify_license(&clean_text(signed.get("payload")), &clean_text(signed.get("signature"))).ok_or("La licencia guardada no es válida")?;
    let key = clean_text(lic.get("license_key"));
    let secret = clean_text(lic.get("unlock_secret"));
    if key.is_empty() || secret.is_empty() || code.len() != 8 {
        return Err("Código no válido".into());
    }
    let (now, _) = effective_now(conn);
    let today = now.with_timezone(&chrono::Local).date_naive();
    let valid = [-1i64, 0, 1].iter().any(|d| unlock_code_for(&key, &secret, today + chrono::Duration::days(*d)) == code);
    if !valid {
        return Err("Código no válido. Revisa que lo hayas escrito igual que te lo dictaron.".into());
    }
    let until = today + chrono::Duration::days(LICENSE_UNLOCK_DAYS);
    create_item(conn, "license", "unlock", &json!({"until": until.format("%Y-%m-%d").to_string(), "appliedAt": now_iso(), "user": display_or_username(&user)}))?;
    Ok(license_status(conn))
}

// La pantalla pregunta el estado de la licencia (no usa la red: la trae el hilo de la nube).
#[tauri::command]
fn check_license(db: tauri::State<DbConn>) -> Value {
    match db.0.lock() {
        Ok(conn) => { get_or_create_license_key(&conn); license_status(&conn) }
        Err(_) => json!({"ok": false, "error": "Error de base de datos local"}),
    }
}

// Pide la licencia firmada a la nube (la llama el hilo de envio, fuera del candado).
fn fetch_signed_license(token: &str) -> Result<(String, String), String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client.post(LICENSE_FN_URL).header("Content-Type", "application/json")
        .json(&json!({"token": token})).send().map_err(|_| "Sin conexion con la nube".to_string())?;
    let status = resp.status();
    let body: Value = resp.json().map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(clean_text(body.get("error")));
    }
    Ok((clean_text(body.get("payload")), clean_text(body.get("signature"))))
}

// ---------- operaciones ----------

fn op_bootstrap(conn: &Connection) -> Result<Value, String> {
    let users = list_items(conn, "users");
    let settings = read_settings(conn);
    Ok(json!({"ok": true, "needsSetup": users.is_empty(), "userCount": users.len(), "settings": settings}))
}

fn op_setup_admin(conn: &Connection, payload: &Value) -> Result<Value, String> {
    let users = list_items(conn, "users");
    if !users.is_empty() {
        return Ok(json!({"ok": false, "error": "La tienda ya tiene usuarios configurados"}));
    }
    let mut input = payload.clone();
    if let Value::Object(m) = &mut input {
        m.insert("role".into(), json!("admin"));
        m.insert("active".into(), json!(true));
    }
    let user = create_user_record(conn, &input, "admin")?;
    Ok(json!({"ok": true, "user": user}))
}

fn op_login(conn: &Connection, sessions: &mut HashMap<String, Session>, payload: &Value) -> Result<Value, String> {
    let code = first_nonempty(payload, &["code", "loginCode", "pin"]);
    let username = { let u = clean_text(payload.get("username")); if !u.is_empty() { u } else { code.clone() } };
    let password = { let p = clean_text(payload.get("password")); if !p.is_empty() { p } else { code.clone() } };
    let users = list_items(conn, "users");

    let mut candidates: Vec<(String, String)> = vec![(username.clone(), password.clone()), (password.clone(), username.clone())];
    if !code.is_empty() { candidates.push((code.clone(), code.clone())); }

    let mut user: Option<Value> = None;
    let mut matched_username = String::new();
    for (cu, cp) in &candidates {
        if let Some(found) = users.iter().find(|u| clean_text(u.get("username")) == *cu && not_false(u.get("active"))) {
            if hash_password(cp, &clean_text(found.get("salt"))) == clean_text(found.get("passwordHash")) {
                user = Some(found.clone());
                matched_username = cu.clone();
                break;
            }
        }
    }
    if user.is_none() {
        let single_key = if !code.is_empty() { code.clone() }
            else if !username.is_empty() && username == password { username.clone() }
            else { String::new() };
        if !single_key.is_empty() {
            let matches: Vec<&Value> = users.iter().filter(|u| {
                not_false(u.get("active")) && hash_password(&single_key, &clean_text(u.get("salt"))) == clean_text(u.get("passwordHash"))
            }).collect();
            if matches.len() == 1 {
                user = Some(matches[0].clone());
                matched_username = clean_text(matches[0].get("username"));
            } else if matches.len() > 1 {
                return Ok(json!({"ok": false, "error": "Clave duplicada. Cambia una de las claves desde Usuarios."}));
            }
        }
    }
    let mut user = match user {
        Some(u) => u,
        None => return Ok(json!({"ok": false, "error": "Usuario o contrasena incorrectos"})),
    };
    let token = random_text();
    sessions.insert(token.clone(), Session { username: matched_username.clone(), expires_at: now_millis() + 1000 * 60 * 60 * 14 });
    patch_item(conn, "users", &matched_username, &json!({"lastLogin": now_iso()}))?;
    user["lastLogin"] = json!(now_iso());
    Ok(json!({"ok": true, "sessionToken": token, "user": public_user(&user)}))
}

fn op_logout(sessions: &mut HashMap<String, Session>, token: &str) -> Value {
    sessions.remove(token);
    json!({"ok": true})
}

fn op_data(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    let role = clean_text(user.get("role"));
    let admin = role == "admin";
    let manager = admin || role == "encargado";
    let perms = read_role_permissions(conn);
    let sees_ops = manager || has_permission(&perms, &role, "movements") || has_permission(&perms, &role, "counts");
    // Al abrir solo se cargan los ultimos 45 dias (o desde que se abrio la caja, si el
    // turno es mas largo). NADA se borra: lo anterior se consulta con op_history.
    let cash_state = get_item(conn, "cash_state", "current").unwrap_or_else(|| json!({"periodStart": "", "openingAmount": 0.0, "isOpen": false}));
    let mut since = (Utc::now() - chrono::Duration::days(HISTORY_DAYS_LOADED)).to_rfc3339_opts(SecondsFormat::Millis, true);
    let period_start = clean_text(cash_state.get("periodStart"));
    if !period_start.is_empty() && period_start < since { since = period_start; }
    let products = list_items(conn, "products");
    let moves = if sees_ops { list_items_between(conn, "moves", &since, "") } else { vec![] };
    let counts = if sees_ops { list_items_between(conn, "counts", &since, "") } else { vec![] };
    let sales = list_items_between(conn, "sales", &since, "");
    let settings = read_settings(conn);
    let categories = list_items(conn, "categories");
    let units = list_items(conn, "units");
    let suppliers = list_items(conn, "suppliers");
    let presentations = list_items(conn, "presentations");
    let users: Vec<Value> = if admin { list_items(conn, "users").iter().map(public_user).collect() } else { vec![] };
    let cash_cuts = list_items_between(conn, "cash_cuts", &since, "");
    // mermas del mes (hora local de la PC), sin cargar todos los movimientos del mes
    let month_start = {
        use chrono::Datelike;
        let now = chrono::Local::now();
        chrono::NaiveDate::from_ymd_opt(now.year(), now.month(), 1)
            .and_then(|d| d.and_hms_opt(0, 0, 0))
            .and_then(|dt| dt.and_local_timezone(chrono::Local).single())
            .map(|dt| dt.with_timezone(&Utc).to_rfc3339_opts(SecondsFormat::Millis, true))
            .unwrap_or_default()
    };
    let waste_month: f64 = if sees_ops {
        list_items_between(conn, "moves", &month_start, "").iter()
            .filter(|m| clean_text(m.get("type")) == "merma")
            .map(|m| num_of(m.get("totalCost")).abs()).sum()
    } else { 0.0 };
    Ok(json!({
        "ok": true, "user": public_user(&user), "products": products, "moves": moves,
        "counts": counts, "sales": sales, "users": users, "settings": settings,
        "categories": categories, "units": units, "suppliers": suppliers, "presentations": presentations,
        "cashState": cash_state, "cashCuts": cash_cuts, "rolePermissions": perms,
        "historyFrom": since,
        "summary": {"wasteMonth": waste_month},
        "pharmacy": pharmacy_enabled(conn),
        "pharmacyLocal": get_item(conn, "pharmacy", "mode").map(|m| truthy_opt(m.get("enabled"))).unwrap_or(false),
        "pharmacyLicense": license_modules(conn).iter().any(|m| m == "farmacia"),
        "lots": all_lots_with_stock(conn),
        "today": local_today()
    }))
}

// Al abrir: 8 dias (resumen de hoy, grafica de 7 dias). Las tablas de historial piden
// su rango (30 dias por defecto, o cualquier fecha) solo cuando se abren.
const HISTORY_DAYS_LOADED: i64 = 8;

// Consulta del historial por fechas (todo lo guardado, sin limite de antiguedad).
// from/to: instantes ISO (la pantalla los calcula con la hora local del dia elegido).
fn op_history(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    let role = clean_text(user.get("role"));
    let manager = role == "admin" || role == "encargado";
    let perms = read_role_permissions(conn);
    let sees_ops = manager || has_permission(&perms, &role, "movements") || has_permission(&perms, &role, "counts");
    let kind = clean_text(payload.get("kind"));
    let store = match kind.as_str() {
        "sales" => "sales",
        "cash_cuts" => "cash_cuts",
        "moves" => "moves",
        "counts" => "counts",
        _ => return Err("Historial no reconocido".into()),
    };
    if (store == "moves" || store == "counts") && !sees_ops {
        return Err("No autorizado".into());
    }
    let mut rows = list_items_between(conn, store, &clean_text(payload.get("from")), &clean_text(payload.get("to")));
    rows.sort_by(|a, b| clean_text(b.get("timestamp")).cmp(&clean_text(a.get("timestamp"))));
    Ok(json!({"ok": true, "kind": kind, "rows": rows}))
}

// Kardex de un producto (v0.2.16, solo lectura): todos sus movimientos del periodo
// (ventas, cancelaciones, entradas, salidas, mermas, conteos y los del panel), del mas
// nuevo al mas viejo, con totales. Mismos permisos que el historial de movimientos.
fn op_product_kardex(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    let role = clean_text(user.get("role"));
    let perms = read_role_permissions(conn);
    let sees_ops = role == "admin" || role == "encargado" || has_permission(&perms, &role, "movements") || has_permission(&perms, &role, "counts");
    if !sees_ops { return Err("No autorizado".into()); }
    let sku = clean_text(payload.get("sku"));
    if sku.is_empty() { return Err("Elige un producto".into()); }
    let product = get_item(conn, "products", &sku);
    let from = clean_text(payload.get("from"));
    let to = clean_text(payload.get("to"));
    let mut sql = String::from("SELECT data FROM store_data WHERE store = 'moves' AND json_extract(data, '$.sku') = ?1");
    let mut args: Vec<&dyn rusqlite::ToSql> = vec![&sku];
    if !from.is_empty() { sql.push_str(&format!(" AND json_extract(data, '$.timestamp') >= ?{}", args.len() + 1)); args.push(&from); }
    if !to.is_empty() { sql.push_str(&format!(" AND json_extract(data, '$.timestamp') < ?{}", args.len() + 1)); args.push(&to); }
    let mut rows: Vec<Value> = match conn.prepare(&sql) {
        Ok(mut stmt) => match stmt.query_map(args.as_slice(), |row| row.get::<_, String>(0)) {
            Ok(r) => r.filter_map(|r| r.ok()).filter_map(|s| serde_json::from_str::<Value>(&s).ok()).collect(),
            Err(e) => return Err(e.to_string()),
        },
        Err(e) => return Err(e.to_string()),
    };
    rows.sort_by(|a, b| clean_text(b.get("timestamp")).cmp(&clean_text(a.get("timestamp"))).then(clean_text(b.get("id")).cmp(&clean_text(a.get("id")))));
    let (mut entradas, mut salidas, mut ventas, mut devoluciones) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
    for m in &rows {
        let q = num_of(m.get("quantity"));
        match clean_text(m.get("type")).as_str() {
            "venta" => ventas -= q,
            "devolucion_venta" => devoluciones += q,
            _ if q > 0.0 => entradas += q,
            _ => salidas -= q,
        }
    }
    Ok(json!({
        "ok": true, "sku": sku,
        "product": product.map(|p| json!({
            "sku": sku, "name": clean_text(p.get("name")), "barcode": clean_text(p.get("barcode")),
            "stock": num_of(p.get("stock")), "category": clean_text(p.get("category")), "active": not_false(p.get("active"))
        })),
        "rows": rows,
        "totals": {"entradas": entradas, "salidas": salidas, "ventas": ventas, "devoluciones": devoluciones}
    }))
}

// Diagnostico de inventario (solo lectura): codigos duplicados, existencias negativas
// o en cero, y ventas cuyo descuento no tiene su movimiento registrado.
fn op_inventory_diagnostics(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    assert_role(&user, &["admin", "encargado"])?;
    let products = list_items(conn, "products");
    let brief = |p: &Value| json!({
        "sku": clean_text(p.get("sku")), "name": clean_text(p.get("name")),
        "barcode": clean_text(p.get("barcode")), "stock": num_of(p.get("stock")),
        "active": not_false(p.get("active"))
    });
    let mut groups: HashMap<String, Vec<Value>> = HashMap::new();
    for p in &products {
        let code = norm_code(&clean_text(p.get("barcode")));
        if !code.is_empty() { groups.entry(code).or_default().push(brief(p)); }
    }
    let mut duplicates: Vec<Value> = groups.into_iter().filter(|(_, v)| v.len() > 1)
        .map(|(k, v)| json!({"code": k, "products": v})).collect();
    duplicates.sort_by(|a, b| clean_text(a.get("code")).cmp(&clean_text(b.get("code"))));
    let negative: Vec<Value> = products.iter().filter(|p| num_of(p.get("stock")) < 0.0).map(|p| brief(p)).collect();
    let zero: Vec<Value> = products.iter().filter(|p| num_of(p.get("stock")) == 0.0 && not_false(p.get("active"))).map(|p| brief(p)).collect();

    let from = clean_text(payload.get("from"));
    let to = clean_text(payload.get("to"));
    let sales = list_items_between(conn, "sales", &from, &to);
    let moves = list_items_between(conn, "moves", &from, "");
    let mut has_move: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    for m in &moves {
        if clean_text(m.get("type")) == "venta" {
            has_move.insert((clean_text(m.get("reference")), clean_text(m.get("sku"))));
        }
    }
    let mut missing: Vec<Value> = vec![];
    for sale in &sales {
        let sid = clean_text(sale.get("id"));
        let lines: Vec<Value> = serde_json::from_str(&clean_text(sale.get("itemsJson"))).unwrap_or_default();
        for line in &lines {
            let sku = clean_text(line.get("sku"));
            if !sku.is_empty() && !has_move.contains(&(sid.clone(), sku.clone())) {
                missing.push(json!({
                    "saleId": sid, "timestamp": clean_text(sale.get("timestamp")), "sku": sku,
                    "name": clean_text(line.get("name")), "qty": num_of(line.get("qty")),
                    "cancelled": truthy_opt(sale.get("cancelled"))
                }));
            }
        }
    }
    Ok(json!({
        "ok": true, "duplicates": duplicates, "negative": negative, "zero": zero,
        "missingMoves": missing, "checkedSales": sales.len(), "from": from, "to": to
    }))
}

fn op_open_cash_register(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    assert_permission(conn, &user, "cashcut")?;
    let existing_state = get_item(conn, "cash_state", "current").unwrap_or_else(|| json!({"isOpen": false}));
    if existing_state.get("isOpen").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Err("La caja ya esta abierta. Genera un Corte Z antes de abrir un turno nuevo.".into());
    }
    let opening = num_of(payload.get("openingAmount"));
    let now = now_iso();
    let state_rec = json!({"periodStart": now, "openingAmount": opening, "isOpen": true});
    create_item(conn, "cash_state", "current", &state_rec)?;
    let id = format!("APER-{}-{}", now_millis(), random_suffix());
    let hist = json!({
        "id": id, "type": "apertura", "timestamp": now, "periodStart": now, "periodEnd": now,
        "openingAmount": opening, "total": 0.0, "salesCount": 0, "payments": json!({}),
        "user": display_or_username(&user), "notes": clean_text(payload.get("notes"))
    });
    create_item(conn, "cash_cuts", &id, &hist)?;
    Ok(json!({"ok": true, "cashState": state_rec, "cut": hist}))
}

fn op_cash_cut(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    assert_permission(conn, &user, "cashcut")?;
    let cut_type = clean_text(payload.get("type"));
    if !["x", "z"].contains(&cut_type.as_str()) {
        return Err("Tipo de corte no reconocido".into());
    }
    if cut_type == "z" {
        let pending_held = num_of(payload.get("pendingHeldTickets")) as i64;
        let pending_cart = num_of(payload.get("pendingCartItems")) as i64;
        if pending_held > 0 || pending_cart > 0 {
            return Err(format!(
                "No se puede cerrar el turno (Corte Z): hay {} ticket(s) en espera y/o un ticket actual con {} producto(s) sin cobrar. Cobra o cancela esos tickets primero.",
                pending_held, pending_cart
            ));
        }
    }
    let cash_state = get_item(conn, "cash_state", "current").unwrap_or_else(|| json!({"isOpen": false}));
    if !cash_state.get("isOpen").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Err("No hay una caja abierta. Abre la caja antes de generar un corte.".into());
    }
    let period_start = clean_text(cash_state.get("periodStart"));
    let opening = num_of(cash_state.get("openingAmount"));
    let now = now_iso();
    let sales = list_items_between(conn, "sales", &period_start, "");
    let period_sales: Vec<&Value> = sales
        .iter()
        .filter(|s| (period_start.is_empty() || clean_text(s.get("timestamp")) >= period_start) && !truthy_opt(s.get("cancelled")))
        .collect();
    let total: f64 = period_sales.iter().map(|s| num_of(s.get("total"))).sum();
    let mut by_payment: HashMap<String, f64> = HashMap::new();
    for s in &period_sales {
        if let Some(breakdown) = s.get("paymentBreakdown").and_then(|v| v.as_object()) {
            if !breakdown.is_empty() {
                for (k, v) in breakdown {
                    *by_payment.entry(k.clone()).or_insert(0.0) += v.as_f64().unwrap_or(0.0);
                }
                continue;
            }
        }
        let pay = { let p = clean_text(s.get("paymentMethod")); if p.is_empty() { "Efectivo".to_string() } else { p } };
        *by_payment.entry(pay).or_insert(0.0) += num_of(s.get("total"));
    }
    let id = format!("{}-{}-{}", if cut_type == "z" { "CORTEZ" } else { "CORTEX" }, now_millis(), random_suffix());
    let hist = json!({
        "id": id, "type": cut_type, "timestamp": now, "periodStart": period_start, "periodEnd": now,
        "openingAmount": opening, "total": total, "salesCount": period_sales.len(),
        "payments": json!(by_payment),
        "user": display_or_username(&user), "notes": clean_text(payload.get("notes"))
    });
    create_item(conn, "cash_cuts", &id, &hist)?;
    if cut_type == "z" {
        let new_state = json!({"periodStart": "", "openingAmount": 0.0, "isOpen": false});
        create_item(conn, "cash_state", "current", &new_state)?;
    }
    Ok(json!({"ok": true, "cut": hist}))
}


fn op_save_user(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    assert_role(&user, &["admin"])?;
    let editing_username = clean_text(payload.get("editingUsername"));
    let username = clean_text(payload.get("username"));
    if !is_username(&username) {
        return Err("El usuario debe tener al menos 4 digitos numericos".into());
    }
    let users = list_items(conn, "users");
    let existing = if !editing_username.is_empty() {
        users.iter().find(|u| clean_text(u.get("username")) == editing_username).cloned()
    } else { None };
    if existing.is_none() {
        if !clean_text(payload.get("password")).is_empty() {
            let new_user = create_user_record(conn, payload, "cajero")?;
            return Ok(json!({"ok": true, "user": new_user}));
        }
        return Err("Usuario no encontrado".into());
    }
    let existing = existing.unwrap();
    if editing_username != username && users.iter().any(|u| clean_text(u.get("username")) == username) {
        return Err("Ese usuario ya existe".into());
    }
    let mut record = existing.clone();
    record["username"] = json!(username);
    let display_name_value = { let d = clean_text(payload.get("displayName")); if d.is_empty() { username.clone() } else { d } };
    record["displayName"] = json!(display_name_value);
    record["role"] = json!(normalize_role(&clean_text(payload.get("role"))));
    record["active"] = json!(payload.get("active").map(truthy).unwrap_or(true));
    let new_password = { let a = clean_text(payload.get("newPassword")); if !a.is_empty() { a } else { clean_text(payload.get("password")) } };
    if !new_password.is_empty() {
        if new_password.len() < 4 {
            return Err("La contrasena debe tener al menos 4 caracteres".into());
        }
        let salt = random_text();
        record["salt"] = json!(salt.clone());
        record["passwordHash"] = json!(hash_password(&new_password, &salt));
    }
    if editing_username != username {
        create_item(conn, "users", &username, &record)?;
        delete_item(conn, "users", &editing_username)?;
    } else {
        create_item(conn, "users", &username, &record)?;
    }
    sessions.retain(|_, s| s.username != editing_username);
    Ok(json!({"ok": true, "user": public_user(&record)}))
}

fn op_delete_user(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    assert_role(&user, &["admin"])?;
    let username = clean_text(payload.get("username"));
    if username.is_empty() { return Err("Falta usuario".into()); }
    if username == clean_text(user.get("username")) {
        return Err("No puedes eliminar el usuario activo".into());
    }
    delete_item(conn, "users", &username)?;
    sessions.retain(|_, s| s.username != username);
    Ok(json!({"ok": true}))
}

fn op_save_settings(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    assert_permission(conn, &user, "settings")?;
    let settings = normalize_settings(payload);
    let record = json!({"key": "app", "value": settings.to_string()});
    create_item(conn, "settings", "app", &record)?;
    Ok(json!({"ok": true, "settings": settings}))
}

fn catalog_store(kind: &str) -> Option<&'static str> {
    match kind {
        "category" => Some("categories"),
        "unit" => Some("units"),
        "supplier" => Some("suppliers"),
        "presentation" => Some("presentations"),
        _ => None,
    }
}

fn op_save_catalog(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    assert_permission(conn, &user, "catalogs")?;
    let kind = clean_text(payload.get("kind"));
    let store = catalog_store(&kind).ok_or_else(|| "Catalogo no reconocido".to_string())?;
    let name = clean_text(payload.get("name"));
    if name.is_empty() { return Err("Falta nombre".into()); }
    let id = { let i = clean_text(payload.get("id")); if !i.is_empty() { i } else { slug(&name) } };
    let rows = list_items(conn, store);
    let mut record = json!({
        "id": id,
        "name": name,
        "active": payload.get("active").map(truthy).unwrap_or(true),
        "sortOrder": payload.get("sortOrder").and_then(|v| v.as_f64()).unwrap_or((rows.len() + 1) as f64)
    });
    match kind.as_str() {
        "category" => record["description"] = json!(clean_text(payload.get("description"))),
        "unit" => {
            let abbreviation_value = { let a = clean_text(payload.get("abbreviation")); if a.is_empty() { name.clone() } else { a } };
            record["abbreviation"] = json!(abbreviation_value);
        }
        "supplier" => {
            record["phone"] = json!(clean_text(payload.get("phone")));
            record["notes"] = json!(clean_text(payload.get("notes")));
        }
        "presentation" => record["description"] = json!(clean_text(payload.get("description"))),
        _ => {}
    }
    create_item(conn, store, &id, &record)?;
    Ok(json!({"ok": true, "item": record}))
}

fn op_delete_catalog(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    assert_permission(conn, &user, "catalogs")?;
    let kind = clean_text(payload.get("kind"));
    let id = clean_text(payload.get("id"));
    let store = catalog_store(&kind);
    let store = match store {
        Some(s) if !id.is_empty() => s,
        _ => return Err("Catalogo no reconocido".into()),
    };
    delete_item(conn, store, &id)?;
    Ok(json!({"ok": true}))
}

// v0.2.27: "¿Lleva caducidad?" de un producto (farmacia): "si", "no" o "" (sin definir).
fn clean_expiry_mode(v: Option<&Value>) -> String {
    let t = fold_text(&clean_text(v));
    if t == "si" || t == "true" { "si".into() } else if t == "no" || t == "false" { "no".into() } else { String::new() }
}

fn fold_text(t: &str) -> String {
    t.trim().to_lowercase().chars().map(|c| match c { 'á' => 'a', 'é' => 'e', 'í' => 'i', 'ó' => 'o', 'ú' => 'u', 'ü' => 'u', _ => c }).collect()
}

// v0.2.27: un producto que lleva caducidad entra con lote y caducidad (en farmacia).
fn require_lot_and_expiry(name: &str, lot: &str, expiry: &str) -> Result<(), String> {
    if expiry.is_empty() || lot.is_empty() {
        return Err(format!("LOTE_REQUERIDO: \"{}\" lleva caducidad: escribe el lote (o S/L si la caja no trae) y la fecha de caducidad.", name));
    }
    Ok(())
}

fn op_save_product(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    assert_permission(conn, &user, "products")?;
    let rec = payload.get("record").cloned().unwrap_or_else(|| payload.clone());
    let products = list_items(conn, "products");
    // La pantalla indica si es un alta ("new") o una edicion ("edit"). En un alta se
    // ignora cualquier editingSku que haya quedado: asi un producto nuevo NUNCA pisa a otro.
    let mode = clean_text(payload.get("mode"));
    let editing_sku = if mode == "new" { String::new() } else {
        let a = clean_text(payload.get("editingSku")); if !a.is_empty() { a } else { clean_text(rec.get("editingSku")) }
    };
    let existing = if !editing_sku.is_empty() {
        products.iter().find(|p| clean_text(p.get("sku")) == editing_sku).cloned()
    } else { None };
    // El identificador interno (campo "sku") ya no lo escribe nadie: es automatico,
    // nunca se muestra y nunca se reutiliza. Un producto existente conserva el suyo
    // para no romper ventas, movimientos ni conteos historicos.
    if !editing_sku.is_empty() && existing.is_none() {
        return Err("Producto no encontrado. Recarga la pantalla e intenta de nuevo.".into());
    }
    let sku = if let Some(e) = &existing {
        clean_text(e.get("sku"))
    } else {
        let mut candidate;
        loop {
            candidate = format!("P{}{}", now_millis(), random_suffix());
            if !products.iter().any(|p| clean_text(p.get("sku")) == candidate) { break; }
        }
        candidate
    };
    let exists = products.iter().any(|p| clean_text(p.get("sku")) == sku);
    let barcode = clean_text(rec.get("barcode"));
    let barcode_required = match &existing { None => true, Some(e) => !clean_text(e.get("barcode")).is_empty() };
    if barcode.is_empty() && barcode_required {
        return Err("El codigo de barras es obligatorio. Escanealo o escribelo para guardar el producto.".into());
    }
    if !barcode.is_empty() {
        let wanted = norm_code(&barcode);
        if let Some(dup) = products.iter().find(|p| clean_text(p.get("sku")) != sku && !wanted.is_empty() && norm_code(&clean_text(p.get("barcode"))) == wanted) {
            return Err(format!("Ese código de barras ya está asignado a \"{}\" ({}). Cada producto necesita un código único para que el escaneo no descuente el producto equivocado.", clean_text(dup.get("name")), clean_text(dup.get("sku"))));
        }
    }
    // Cambiar a la vez el nombre y el codigo de barras de un producto existente casi
    // siempre es un "producto nuevo" capturado por error sobre otro: se pide confirmar.
    if let Some(e) = &existing {
        let old_name = clean_text(e.get("name"));
        let old_barcode = clean_text(e.get("barcode"));
        let new_name = clean_text(rec.get("name"));
        let renamed = !old_name.is_empty() && old_name.to_lowercase() != new_name.to_lowercase();
        let recoded = !old_barcode.is_empty() && old_barcode != barcode;
        if renamed && recoded && !truthy_opt(payload.get("confirmRename")) {
            return Err(format!(
                "CONFIRMAR: Vas a convertir \"{}\" (código {}) en \"{}\" (código {}). Conservará su existencia y su historial de ventas. Si querías dar de alta un producto nuevo, elige Cancelar y usa Cancelar edición.",
                old_name, old_barcode, new_name, barcode
            ));
        }
    }
    let cost = num_of(rec.get("cost"));
    let price = num_of(rec.get("price"));
    let (cost_iva, cost_wo) = iva_parts(cost);
    let (price_iva, price_wo) = iva_parts(price);
    let stock = if let Some(e) = &existing { num_of(e.get("stock")) } else { num_of(rec.get("stock")) };
    // v0.2.27: si la pantalla no los manda, un producto existente conserva los suyos
    let keep = |key: &str| -> Option<Value> { if rec.get(key).is_some() { rec.get(key).cloned() } else { existing.as_ref().and_then(|e| e.get(key).cloned()) } };
    let expiry_mode = clean_expiry_mode(keep("expiryMode").as_ref());
    let ingredient: String = clean_text(keep("ingredient").as_ref()).chars().take(120).collect();
    let record = json!({
        "sku": sku,
        "barcode": barcode,
        "name": clean_text(rec.get("name")),
        "category": clean_text(rec.get("category")),
        "presentation": clean_text(rec.get("presentation")),
        "supplier": clean_text(rec.get("supplier")),
        "unit": ({ let u = clean_text(rec.get("unit")); if u.is_empty() { "pieza".to_string() } else { u } }),
        "cost": cost, "price": price,
        "costIva": cost_iva, "priceIva": price_iva,
        "costWithoutIva": cost_wo, "priceWithoutIva": price_wo,
        "stock": stock, "minStock": num_of(rec.get("minStock")),
        "description": clean_text(rec.get("description")),
        "active": not_false(rec.get("active")),
        "expiryMode": expiry_mode, "ingredient": ingredient
    });
    if let Some(e) = &existing {
        let existing_sku = clean_text(e.get("sku"));
        if existing_sku != sku && exists { return Err("Ese SKU ya existe".into()); }
        // v0.2.19: queda registrado quien cambio que (todo junto o nada)
        all_or_nothing(conn, || {
            create_item(conn, "products", &sku, &record)?;
            if existing_sku != sku { delete_item(conn, "products", &existing_sku)?; }
            record_product_edit(conn, e, &record, &display_or_username(&user))
        })?;
    } else {
        // alta: la existencia inicial deja su movimiento (quien y cuanto), todo junto o nada
        let initial = num_of(record.get("stock"));
        if initial < 0.0 { return Err("La existencia inicial no puede ser negativa".into()); }
        // v0.2.27: en farmacia, un producto que lleva caducidad entra con su lote desde el alta
        let lot_code = clean_lot_code(&clean_text(rec.get("lot")))?;
        let expiry = clean_expiry(&clean_text(rec.get("expiry")))?;
        let initial_lot = pharmacy_enabled(conn) && expiry_mode == "si" && initial > 0.0;
        if initial_lot { require_lot_and_expiry(&clean_text(record.get("name")), &lot_code, &expiry)?; }
        all_or_nothing(conn, || {
            create_item(conn, "products", &sku, &record)?;
            if initial_lot { lots_put(conn, &record, &lot_code, &expiry, initial)?; }
            // v0.2.19: toda alta queda registrada (con o sin existencia inicial)
            let reason = if initial > 0.0 { "Alta de producto con existencia inicial" } else { "Alta de producto" };
            record_product_move(conn, "alta_producto", &record, 0.0, initial, &user, reason)
        })?;
    }
    Ok(json!({"ok": true, "product": record}))
}

fn op_delete_product(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    assert_permission(conn, &user, "products")?;
    let sku = clean_text(payload.get("sku"));
    if sku.is_empty() { return Err("Falta SKU".into()); }
    let product = get_item(conn, "products", &sku).ok_or_else(|| "Producto no encontrado".to_string())?;
    // queda registrado quien lo elimino y la existencia que tenia (baja_producto)
    let before = num_of(product.get("stock"));
    all_or_nothing(conn, || {
        record_product_move(conn, "baja_producto", &product, before, 0.0, &user, "Producto eliminado")?;
        // v0.2.23: sus lotes se van con el (la existencia queda en 0)
        for l in lots_all_of(conn, &sku) { delete_item(conn, "lots", &clean_text(l.get("id")))?; }
        delete_item(conn, "products", &sku)
    })?;
    Ok(json!({"ok": true}))
}

// ---------- v0.2.23: lotes y caducidad (modulo farmacia) ----------
// Regla: en un producto, la suma de sus lotes NUNCA pasa de su existencia. Lo que
// sobra de la existencia es "Sin lote" (lo que habia antes de usar lotes y las
// entradas que no dicen lote). La existencia del producto sigue siendo la que manda
// (corte, panel, nube); los lotes solo la reparten. Un producto sin lotes guardados
// funciona exactamente igual que antes, asi que las tiendas sin el modulo no cambian.
// Los lotes viven solo en la caja (almacen "lots", que no sube a la nube todavia).

const LOT_EPS: f64 = 1e-6;

// Modulos que trae la licencia firmada (por ejemplo ["farmacia"]).
fn license_modules(conn: &Connection) -> Vec<String> {
    let signed = get_item(conn, "license", "signed");
    let lic = signed.as_ref().and_then(|s| verify_license(&clean_text(s.get("payload")), &clean_text(s.get("signature"))));
    lic.and_then(|l| l.get("modules").and_then(|v| v.as_array()).cloned())
        .map(|a| a.iter().map(|x| clean_text(Some(x)).to_lowercase()).filter(|s| !s.is_empty()).collect())
        .unwrap_or_default()
}

// El modulo se prende con la licencia (panel) o, mientras se prueba, desde la caja.
fn pharmacy_enabled(conn: &Connection) -> bool {
    let local = get_item(conn, "pharmacy", "mode").map(|m| truthy_opt(m.get("enabled"))).unwrap_or(false);
    local || license_modules(conn).iter().any(|m| m == "farmacia")
}

fn lots_all_of(conn: &Connection, sku: &str) -> Vec<Value> {
    let mut stmt = match conn.prepare("SELECT data FROM store_data WHERE store = 'lots' AND json_extract(data, '$.sku') = ?1") {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    let rows = match stmt.query_map(params![sku], |r| r.get::<_, String>(0)) { Ok(r) => r, Err(_) => return vec![] };
    let mut out: Vec<Value> = rows.filter_map(|r| r.ok()).filter_map(|s| serde_json::from_str::<Value>(&s).ok()).collect();
    // primero el que caduca antes; los que no tienen fecha al final
    out.sort_by(|a, b| lot_order_key(a).cmp(&lot_order_key(b)));
    out
}

// Lotes con piezas, ordenados por caducidad.
fn lots_of(conn: &Connection, sku: &str) -> Vec<Value> {
    lots_all_of(conn, sku).into_iter().filter(|l| num_of(l.get("qty")) > LOT_EPS).collect()
}

fn lot_order_key(l: &Value) -> (String, String) {
    let e = clean_text(l.get("expiry"));
    (if e.is_empty() { "9999-99-99".to_string() } else { e }, clean_text(l.get("createdAt")))
}

fn lots_total(lots: &[Value]) -> f64 {
    lots.iter().map(|l| num_of(l.get("qty"))).sum()
}

fn local_today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

fn clean_expiry(raw: &str) -> Result<String, String> {
    let t = raw.trim();
    if t.is_empty() { return Ok(String::new()); }
    chrono::NaiveDate::parse_from_str(t, "%Y-%m-%d")
        .map(|d| d.format("%Y-%m-%d").to_string())
        .map_err(|_| "La fecha de caducidad no es válida.".to_string())
}

fn clean_lot_code(raw: &str) -> Result<String, String> {
    let t = raw.trim().to_uppercase();
    if t.chars().count() > 40 { return Err("El lote es muy largo (máximo 40 caracteres).".into()); }
    Ok(t)
}

fn lot_taken(l: &Value, qty: f64) -> Value {
    json!({"lotId": clean_text(l.get("id")), "lot": clean_text(l.get("lot")), "expiry": clean_text(l.get("expiry")), "qty": qty})
}

fn lot_set_qty(conn: &Connection, l: &Value, qty: f64) -> Result<(), String> {
    let mut rec = l.clone();
    rec["qty"] = json!(if qty.abs() < LOT_EPS { 0.0 } else { qty });
    create_item(conn, "lots", &clean_text(l.get("id")), &rec)
}

// Saca `qty` piezas de un producto ANTES de cambiar su existencia: primero de
// "Sin lote" y despues del lote que caduca antes (FEFO). `prefer` = id de un lote que
// se quiere sacar primero (por ejemplo la merma de un lote caducado). En una venta
// (allow_expired = false) nunca se toma un lote ya caducado. Devuelve de donde salio
// cada pieza, para guardarlo en el movimiento. Sin lotes guardados no hace nada.
fn lots_take(conn: &Connection, product: &Value, qty: f64, prefer: &str, allow_expired: bool) -> Result<Vec<Value>, String> {
    let sku = clean_text(product.get("sku"));
    let lots = lots_of(conn, &sku);
    if qty <= LOT_EPS || (lots.is_empty() && prefer.is_empty()) { return Ok(vec![]); }
    let name = clean_text(product.get("name"));
    let today = local_today();
    let mut need = qty;
    let mut taken: Vec<Value> = vec![];
    let mut expired_skipped: Option<Value> = None;
    let mut used: Vec<String> = vec![];
    if !prefer.is_empty() {
        let l = lots.iter().find(|l| clean_text(l.get("id")) == prefer)
            .ok_or_else(|| format!("Ese lote de \"{}\" ya no tiene piezas.", name))?;
        let have = num_of(l.get("qty"));
        let t = have.min(need);
        lot_set_qty(conn, l, have - t)?;
        taken.push(lot_taken(l, t));
        used.push(prefer.to_string());
        need -= t;
    }
    let loose = (num_of(product.get("stock")) - lots_total(&lots)).max(0.0);
    if need > LOT_EPS && loose > LOT_EPS {
        let t = loose.min(need);
        taken.push(json!({"lotId": "", "lot": "", "expiry": "", "qty": t}));
        need -= t;
    }
    for l in &lots {
        if need <= LOT_EPS { break; }
        let id = clean_text(l.get("id"));
        if used.contains(&id) { continue; }
        let exp = clean_text(l.get("expiry"));
        if !allow_expired && !exp.is_empty() && exp < today {
            if expired_skipped.is_none() { expired_skipped = Some(l.clone()); }
            continue;
        }
        let have = num_of(l.get("qty"));
        let t = have.min(need);
        lot_set_qty(conn, l, have - t)?;
        taken.push(lot_taken(l, t));
        need -= t;
    }
    if need > LOT_EPS {
        if let Some(e) = expired_skipped {
            let lot = clean_text(e.get("lot"));
            return Err(format!(
                "CADUCADO: Solo quedan piezas caducadas de \"{}\" (lote {}, caducó el {}). No se pueden vender: sácalas como merma por caducidad.",
                name, if lot.is_empty() { "sin código".to_string() } else { lot }, clean_text(e.get("expiry"))
            ));
        }
        return Err(format!("Los lotes de \"{}\" no alcanzan para sacar {}. Revisa sus lotes en Caducidades.", name, fmt_qty(qty)));
    }
    Ok(taken)
}

// Agrega piezas a un lote (mismo codigo y misma caducidad se suman).
fn lots_put(conn: &Connection, product: &Value, lot: &str, expiry: &str, qty: f64) -> Result<Value, String> {
    let sku = clean_text(product.get("sku"));
    let existing = lots_all_of(conn, &sku).into_iter()
        .find(|l| clean_text(l.get("lot")) == lot && clean_text(l.get("expiry")) == expiry);
    let rec = match existing {
        Some(l) => { let mut r = l.clone(); r["qty"] = json!(num_of(l.get("qty")) + qty); r }
        None => json!({
            "id": format!("LOT-{}-{}", now_millis(), random_suffix()), "sku": sku,
            "productName": clean_text(product.get("name")),
            "lot": lot, "expiry": expiry, "qty": qty, "createdAt": now_iso()
        }),
    };
    create_item(conn, "lots", &clean_text(rec.get("id")), &rec)?;
    Ok(lot_taken(&rec, qty))
}

// Regresa piezas a los mismos lotes de donde salieron (cancelar una venta, eliminar
// una salida o merma). Lo que salio de "Sin lote" vuelve solo al subir la existencia.
fn lots_return(conn: &Connection, sku: &str, taken: &[Value]) -> Result<(), String> {
    for t in taken {
        let id = clean_text(t.get("lotId"));
        let qty = num_of(t.get("qty"));
        if id.is_empty() || qty <= LOT_EPS { continue; }
        match get_item(conn, "lots", &id) {
            Some(l) => lot_set_qty(conn, &l, num_of(l.get("qty")) + qty)?,
            None => create_item(conn, "lots", &id, &json!({
                "id": id, "sku": sku, "lot": clean_text(t.get("lot")), "expiry": clean_text(t.get("expiry")),
                "qty": qty, "createdAt": now_iso()
            }))?,
        }
    }
    Ok(())
}

// Quita piezas de los lotes exactos de una entrada (eliminar esa entrada).
fn lots_remove_exact(conn: &Connection, name: &str, taken: &[Value]) -> Result<(), String> {
    for t in taken {
        let id = clean_text(t.get("lotId"));
        let qty = num_of(t.get("qty"));
        if id.is_empty() || qty <= LOT_EPS { continue; }
        let l = get_item(conn, "lots", &id).ok_or_else(|| format!("El lote de \"{}\" ya no existe.", name))?;
        let have = num_of(l.get("qty"));
        if have + LOT_EPS < qty {
            let code = clean_text(l.get("lot"));
            return Err(format!(
                "No se puede eliminar: del lote {} de \"{}\" ya salieron piezas (quedan {} de {}). Registra una salida por lo que sí falta.",
                if code.is_empty() { "sin código".to_string() } else { code }, name, fmt_qty(have), fmt_qty(qty)
            ));
        }
        lot_set_qty(conn, &l, have - qty)?;
    }
    Ok(())
}

// Revisa la regla despues de cada cambio: si no se cumple, la operacion se deshace.
fn lots_check(conn: &Connection, sku: &str, name: &str, stock_after: f64) -> Result<(), String> {
    let total = lots_total(&lots_of(conn, sku));
    if total > stock_after + LOT_EPS {
        return Err(format!(
            "No se guardó: los lotes de \"{}\" suman {} y la existencia quedaría en {}. Corrige primero los lotes (merma o salida del lote).",
            name, fmt_qty(total), fmt_qty(stock_after)
        ));
    }
    Ok(())
}

fn moves_of_sale(conn: &Connection, sale_id: &str) -> Vec<Value> {
    let mut stmt = match conn.prepare("SELECT data FROM store_data WHERE store = 'moves' AND json_extract(data, '$.reference') = ?1 AND json_extract(data, '$.type') = 'venta'") {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    let rows = match stmt.query_map(params![sale_id], |r| r.get::<_, String>(0)) { Ok(r) => r, Err(_) => return vec![] };
    rows.filter_map(|r| r.ok()).filter_map(|s| serde_json::from_str::<Value>(&s).ok()).collect()
}

fn lots_in(v: Option<&Value>) -> Vec<Value> {
    v.and_then(|x| x.as_array()).cloned().unwrap_or_default()
}

// Estado del modulo y lotes con piezas (para la pantalla de Caducidades).
fn op_pharmacy_status(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str) -> Result<Value, String> {
    let _user = current_user(true, conn, sessions, token)?.unwrap();
    let local = get_item(conn, "pharmacy", "mode").map(|m| truthy_opt(m.get("enabled"))).unwrap_or(false);
    Ok(json!({"ok": true, "enabled": pharmacy_enabled(conn), "local": local, "licenseModules": license_modules(conn), "today": local_today()}))
}

// Prender o apagar el modulo en esta caja (solo administrador). Apagarlo no borra lotes.
fn op_pharmacy_set(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    assert_role(&user, &["admin"])?;
    let enabled = truthy_opt(payload.get("enabled"));
    create_item(conn, "pharmacy", "mode", &json!({"enabled": enabled, "by": display_or_username(&user), "at": now_iso()}))?;
    op_pharmacy_status(conn, sessions, token)
}

fn all_lots_with_stock(conn: &Connection) -> Vec<Value> {
    let mut v: Vec<Value> = list_items(conn, "lots").into_iter().filter(|l| num_of(l.get("qty")) > LOT_EPS).collect();
    v.sort_by(|a, b| lot_order_key(a).cmp(&lot_order_key(b)));
    v
}

fn op_movement(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    let mtype = { let t = clean_text(payload.get("type")); if t.is_empty() { "entrada_compra".to_string() } else { t } };
    if !["entrada_compra", "salida_manual", "merma"].contains(&mtype.as_str()) {
        return Err(format!("Tipo de movimiento no permitido: {}", mtype));
    }
    // v0.2.18: sin el permiso, un encargado o administrador puede autorizar con su PIN
    // SOLO una entrada (la de "Sin existencia" en la venta). Salidas y mermas no.
    let mut authorized_by = String::new();
    if let Err(no_perm) = assert_permission(conn, &user, "movements") {
        let admin_input = payload.get("admin").cloned().unwrap_or(json!({}));
        let has_admin = !first_nonempty(&admin_input, &["code", "loginCode", "pin", "username"]).is_empty();
        if !has_admin || mtype != "entrada_compra" { return Err(no_perm); }
        let admin = verify_supervisor(conn, &admin_input)?;
        authorized_by = display_or_username(&admin);
    }
    let sku = clean_text(payload.get("sku"));
    let product = get_item(conn, "products", &sku).ok_or_else(|| "Producto no encontrado".to_string())?;
    let mut qty = num_of(payload.get("quantity")).abs();
    if !qty.is_finite() || qty <= 0.0 || qty > 100000.0 { return Err("La cantidad no es válida".into()); }
    if ["salida_manual", "merma"].contains(&mtype.as_str()) {
        qty = -qty;
        // v0.2.19: toda salida o merma dice por que (control de lo que sale)
        if clean_text(payload.get("reason")).is_empty() {
            return Err("Escribe el motivo de la salida o merma (por ejemplo: caducado, roto, consumo interno).".into());
        }
    }
    let before = num_of(product.get("stock"));
    let after = before + qty;
    // la existencia nunca baja de 0
    if qty < 0.0 && after < -1e-9 {
        return Err(format!("No hay existencia suficiente: \"{}\" tiene {} y quieres sacar {}.", clean_text(product.get("name")), fmt_qty(before.max(0.0)), fmt_qty(-qty)));
    }
    // v0.2.23: lote y caducidad de una entrada (modulo farmacia); en salida o merma,
    // el lote que se quiere sacar (si no, sale el que caduca primero).
    let lot_code = clean_lot_code(&clean_text(payload.get("lot")))?;
    let expiry = clean_expiry(&clean_text(payload.get("expiry")))?;
    let prefer_lot = clean_text(payload.get("lotId"));
    // v0.2.27: "¿Lleva caducidad?" se contesta en la primera entrada y queda en el producto;
    // si lleva, la entrada necesita lote y caducidad.
    let pharmacy = pharmacy_enabled(conn);
    let saved_mode = clean_expiry_mode(product.get("expiryMode"));
    let answer = clean_expiry_mode(payload.get("expiryMode"));
    let set_mode = pharmacy && qty > 0.0 && saved_mode.is_empty() && !answer.is_empty();
    let mode_now = if saved_mode.is_empty() { answer.clone() } else { saved_mode.clone() };
    if pharmacy && qty > 0.0 && mode_now == "si" {
        require_lot_and_expiry(&clean_text(product.get("name")), &lot_code, &expiry)?;
    }
    let with_lot = qty > 0.0 && (!lot_code.is_empty() || !expiry.is_empty()) && pharmacy;
    let name = clean_text(product.get("name"));
    let cost = num_of(product.get("cost"));
    let id = format!("MOV-{}-{}", now_millis(), random_suffix());
    let mut rec = json!({
        "id": id, "timestamp": now_iso(), "type": mtype, "sku": sku,
        "productName": clean_text(product.get("name")),
        "quantity": qty, "stockBefore": before, "stockAfter": after,
        "unitCost": cost, "totalCost": qty * cost,
        "reason": clean_text(payload.get("reason")), "reference": clean_text(payload.get("reference")),
        "user": display_or_username(&user), "authorizedBy": authorized_by, "notes": ""
    });
    all_or_nothing(conn, || {
        let lots = if with_lot {
            vec![lots_put(conn, &product, &lot_code, &expiry, qty)?]
        } else if qty < 0.0 {
            lots_take(conn, &product, -qty, &prefer_lot, true)?
        } else { vec![] };
        if !lots.is_empty() { rec["lots"] = json!(lots); }
        if set_mode { patch_item(conn, "products", &sku, &json!({"stock": after, "expiryMode": answer.clone()}))?; }
        else { patch_item(conn, "products", &sku, &json!({"stock": after}))?; }
        lots_check(conn, &sku, &name, after)?;
        create_item(conn, "moves", &id, &rec)
    })?;
    Ok(json!({"ok": true, "movement": rec}))
}

// v0.2.22: los unicos movimientos que se pueden eliminar en la caja.
const DELETABLE_MOVE_TYPES: [&str; 3] = ["entrada_compra", "salida_manual", "merma"];

fn op_delete_movement(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    assert_permission(conn, &user, "movements")?;
    let mut admin_user = user.clone();
    if let Some(admin_input) = payload.get("admin") {
        if !clean_text(admin_input.get("username")).is_empty() {
            admin_user = verify_supervisor(conn, admin_input)?;
        }
    }
    let id = clean_text(payload.get("id"));
    if id.is_empty() { return Err("Falta movimiento".into()); }
    let moves = list_items(conn, "moves");
    let mv = moves.iter().find(|m| clean_text(m.get("id")) == id).cloned()
        .ok_or_else(|| "Movimiento no encontrado".to_string())?;
    // v0.2.22: solo se borran entradas, salidas y mermas hechas en la caja. Borrar el
    // movimiento de una venta regresaba la existencia aunque la venta seguia cobrada, y
    // borrar un "movimiento eliminado" volvia a aplicar el original (DELFOS, sep. 2026).
    let mv_type = clean_text(mv.get("type"));
    if mv_type == "venta" {
        return Err("No se puede eliminar el movimiento de una venta. Para regresar la mercancía, cancela la venta.".into());
    }
    if !DELETABLE_MOVE_TYPES.contains(&mv_type.as_str()) {
        return Err("Este movimiento no se puede eliminar. Solo se eliminan entradas, salidas y mermas; para corregir la existencia usa una entrada, una salida o el conteo físico.".into());
    }
    if id.starts_with("MOV-PANEL-") {
        return Err("Este movimiento se hizo desde el panel. Se deshace desde el panel, en Modificados.".into());
    }
    let products = list_items(conn, "products");
    let mv_sku = clean_text(mv.get("sku"));
    let product = products.iter().find(|p| clean_text(p.get("sku")) == mv_sku).cloned();
    let mv_qty = num_of(mv.get("quantity"));
    let (stock_before, stock_after) = if let Some(p) = &product {
        let current = num_of(p.get("stock"));
        let corrected = current - mv_qty;
        // v0.2.18: quitar una entrada de mercancia que ya se vendio dejaria negativo
        if mv_qty > 0.0 && corrected < -1e-9 {
            return Err(format!("No se puede eliminar: \"{}\" tiene {} y quitar esta entrada de {} dejaría la existencia en negativo. Registra una salida por lo que sí falta.", clean_text(p.get("name")), fmt_qty(current.max(0.0)), fmt_qty(mv_qty)));
        }
        (json!(current), json!(corrected))
    } else { (json!(""), json!("")) };
    let del_id = format!("MOV-DEL-{}-{}", now_millis(), random_suffix());
    // v0.2.23: los lotes que toco el movimiento se deshacen igual
    let mv_lots = lots_in(mv.get("lots"));
    let mv_name = clean_text(mv.get("productName"));
    let mut rec = json!({
        "id": del_id, "timestamp": now_iso(), "type": "eliminacion_movimiento", "sku": mv_sku,
        "productName": clean_text(mv.get("productName")),
        "quantity": -mv_qty, "stockBefore": stock_before, "stockAfter": stock_after,
        "unitCost": num_of(mv.get("unitCost")), "totalCost": -num_of(mv.get("totalCost")),
        "reason": format!("Eliminacion de {}", id), "reference": id,
        "user": display_or_username(&user), "authorizedBy": display_or_username(&admin_user), "notes": ""
    });
    // todo junto o nada: existencia corregida, movimiento borrado y su registro
    if !mv_lots.is_empty() { rec["lots"] = json!(mv_lots.clone()); }
    all_or_nothing(conn, || {
        if mv_qty > 0.0 { lots_remove_exact(conn, &mv_name, &mv_lots)?; } else { lots_return(conn, &mv_sku, &mv_lots)?; }
        if product.is_some() {
            patch_item(conn, "products", &mv_sku, &json!({"stock": stock_after.clone()}))?;
            lots_check(conn, &mv_sku, &mv_name, num_of(Some(&stock_after)))?;
        }
        delete_item(conn, "moves", &id)?;
        create_item(conn, "moves", &del_id, &rec)
    })?;
    Ok(json!({"ok": true}))
}

fn op_count(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    assert_permission(conn, &user, "counts")?;
    let products = list_items(conn, "products");
    let sku = clean_text(payload.get("sku"));
    let product = products.iter().find(|p| clean_text(p.get("sku")) == sku).cloned()
        .ok_or_else(|| "Producto no encontrado".to_string())?;
    let counted = num_of(payload.get("countedStock"));
    if !counted.is_finite() || counted < 0.0 { return Err("El conteo no puede ser negativo".into()); }
    let before = num_of(product.get("stock"));
    let diff = counted - before;
    let id = format!("CNT-{}-{}", now_millis(), random_suffix());
    let inventory_id = { let i = clean_text(payload.get("inventoryId")); if !i.is_empty() { i } else { format!("INV-{}", now_millis()) } };
    let auth_or_user = { let a = clean_text(payload.get("authorizedBy")); if !a.is_empty() { a } else { display_or_username(&user) } };
    let rec = json!({
        "id": id, "inventoryId": inventory_id, "timestamp": now_iso(), "sku": sku,
        "productName": clean_text(product.get("name")),
        "barcode": clean_text(product.get("barcode")), "category": clean_text(product.get("category")),
        "presentation": clean_text(product.get("presentation")), "unit": clean_text(product.get("unit")),
        "supplier": clean_text(product.get("supplier")),
        "systemStock": before, "countedStock": counted, "difference": diff,
        "user": auth_or_user, "authorizedBy": clean_text(payload.get("authorizedBy")), "notes": clean_text(payload.get("notes"))
    });
    all_or_nothing(conn, || {
    create_item(conn, "counts", &id, &rec)?;
    // v0.2.23: si falta mercancia, sale de "Sin lote" y luego del que caduca antes
    let lots = if diff < 0.0 { lots_take(conn, &product, -diff, "", true)? } else { vec![] };
    patch_item(conn, "products", &sku, &json!({"stock": counted}))?;
    lots_check(conn, &sku, &clean_text(product.get("name")), counted)?;
    if diff != 0.0 {
        let mov_id = format!("MOV-{}-{}-{}", now_millis(), next_seq(), sku);
        let mov = json!({
            "id": mov_id, "timestamp": now_iso(), "type": "ajuste_conteo", "sku": sku,
            "productName": clean_text(product.get("name")),
            "quantity": diff, "stockBefore": before, "stockAfter": counted,
            "unitCost": num_of(product.get("cost")), "totalCost": diff * num_of(product.get("cost")),
            "reason": "Conteo fisico", "reference": id,
            "user": auth_or_user, "authorizedBy": clean_text(payload.get("authorizedBy")), "notes": clean_text(payload.get("notes"))
        });
        let mut mov = mov;
        if !lots.is_empty() { mov["lots"] = json!(lots); }
        create_item(conn, "moves", &mov_id, &mov)?;
    }
    Ok(())
    })?;
    Ok(json!({"ok": true, "count": rec}))
}

// v0.2.18: productos del ticket (lineas ya unidas) cuya existencia no alcanza.
fn stock_shortages(conn: &Connection, items: &[Value]) -> Vec<Value> {
    let mut out = vec![];
    for line in items {
        let sku = clean_text(line.get("sku"));
        if let Some(p) = get_item(conn, "products", &sku) {
            let qty = num_of(line.get("qty"));
            let stock = num_of(p.get("stock"));
            if qty > stock + 1e-9 {
                out.push(json!({"sku": sku, "name": clean_text(p.get("name")), "stock": stock, "qty": qty}));
            }
        }
    }
    out
}

fn short_message(short: &[Value]) -> String {
    let parts: Vec<String> = short.iter().map(|s| {
        let stock = num_of(s.get("stock")).max(0.0);
        format!("\"{}\" (hay {}, se piden {})", clean_text(s.get("name")), fmt_qty(stock), fmt_qty(num_of(s.get("qty"))))
    }).collect();
    format!("SIN_EXISTENCIA: No hay existencia suficiente de {}. Registra la entrada de lo que llegó antes de cobrar.", parts.join(", "))
}

fn fmt_qty(n: f64) -> String {
    if (n - n.round()).abs() < 1e-9 { format!("{}", n.round() as i64) } else { format!("{:.3}", n).trim_end_matches('0').trim_end_matches('.').to_string() }
}

// v0.2.18: guarda un movimiento de alta o baja de producto (no cambia la existencia por si mismo).
fn record_product_move(conn: &Connection, mtype: &str, product: &Value, before: f64, after: f64, user: &Value, reason: &str) -> Result<(), String> {
    record_product_note(conn, mtype, product, before, after, &display_or_username(user), reason, "")
}

// v0.2.19: registro de quien hizo un cambio a un producto (alta, baja, edicion, activar).
// Va en Movimientos (y a la nube) con cantidad 0 cuando la existencia no cambia.
fn record_product_note(conn: &Connection, mtype: &str, product: &Value, before: f64, after: f64, user_label: &str, reason: &str, notes: &str) -> Result<(), String> {
    let sku = clean_text(product.get("sku"));
    let id = format!("MOV-{}-{}", now_millis(), random_suffix());
    let qty = after - before;
    let cost = num_of(product.get("cost"));
    create_item(conn, "moves", &id, &json!({
        "id": id, "timestamp": now_iso(), "type": mtype, "sku": sku,
        "productName": clean_text(product.get("name")),
        "quantity": qty, "stockBefore": before, "stockAfter": after,
        "unitCost": cost, "totalCost": qty * cost,
        "reason": reason, "reference": "", "user": user_label, "authorizedBy": "", "notes": notes
    }))
}

// Que cambio entre dos versiones de un producto, en palabras ("Precio: $10.00 → $12.00; ...").
// No incluye la existencia (esa solo cambia por movimientos) ni activo/inactivo.
fn product_changes(old: &Value, new: &Value) -> String {
    let mut out: Vec<String> = vec![];
    for (key, label) in [("name", "Nombre"), ("barcode", "Código"), ("category", "Categoría"), ("presentation", "Presentación"), ("unit", "Unidad"), ("supplier", "Proveedor"), ("description", "Descripción"), ("ingredient", "Ingrediente activo"), ("expiryMode", "Lleva caducidad")] {
        let (a, b) = (clean_text(old.get(key)), clean_text(new.get(key)));
        if a != b { out.push(format!("{}: \"{}\" → \"{}\"", label, a, b)); }
    }
    for (key, label, money) in [("cost", "Costo", true), ("price", "Precio", true), ("minStock", "Mínimo", false)] {
        let (a, b) = (num_of(old.get(key)), num_of(new.get(key)));
        if (a - b).abs() > 1e-9 {
            out.push(if money { format!("{}: ${:.2} → ${:.2}", label, a, b) } else { format!("{}: {} → {}", label, fmt_qty(a), fmt_qty(b)) });
        }
    }
    out.join("; ")
}

// Anota la edicion y/o el cambio de activo de un producto ya guardado.
fn record_product_edit(conn: &Connection, old: &Value, new: &Value, user_label: &str) -> Result<(), String> {
    let stock = num_of(new.get("stock"));
    let changes = product_changes(old, new);
    if !changes.is_empty() {
        record_product_note(conn, "edicion_producto", new, stock, stock, user_label, "Cambio de datos del producto", &changes)?;
    }
    let (was, now) = (not_false(old.get("active")), not_false(new.get("active")));
    if was != now {
        let (t, r) = if now { ("producto_activado", "Producto activado") } else { ("producto_desactivado", "Producto desactivado") };
        record_product_note(conn, t, new, stock, stock, user_label, r, "")?;
    }
    Ok(())
}

fn op_checkout(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    assert_role(&user, &["admin", "encargado", "cajero"])?;
    // venta hecha en el celular (caja por Wi-Fi): queda marcada para verla en la nube
    let terminal = if clean_text(payload.get("terminal")) == "Celular" { "Celular" } else { "" };
    checkout_core(conn, &display_or_username(&user), payload, terminal)
}

// La venta en si: la usan la caja (op_checkout) y las ventas pedidas desde el panel
// (apply_sale_create). Mismas reglas para las dos: caja abierta y sin vender lo que no hay.
fn checkout_core(conn: &Connection, seller: &str, payload: &Value, terminal: &str) -> Result<Value, String> {
    let cash_state = get_item(conn, "cash_state", "current").unwrap_or_else(|| json!({"isOpen": false}));
    if !cash_state.get("isOpen").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Err("Debes abrir la caja antes de la primera venta. Indica el fondo inicial para comenzar.".into());
    }
    // Une las lineas del mismo producto: si llegaran dos, se descuentan las dos.
    let raw_items = payload.get("items").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let mut items: Vec<Value> = vec![];
    for line in &raw_items {
        let sku = clean_text(line.get("sku"));
        let qty = num_of(line.get("qty"));
        if sku.is_empty() || qty <= 0.0 { return Err("Cantidad invalida".into()); }
        if let Some(prev) = items.iter_mut().find(|l| clean_text(l.get("sku")) == sku) {
            let total_qty = num_of(prev.get("qty")) + qty;
            prev["qty"] = json!(total_qty);
        } else {
            items.push(line.clone());
        }
    }
    if items.is_empty() { return Err("Ticket vacio".into()); }
    let requested_id = { let a = clean_text(payload.get("clientId")); if !a.is_empty() { a } else { clean_text(payload.get("id")) } };
    let id = if !requested_id.is_empty() { requested_id } else { format!("SALE-{}-{}", now_millis(), next_seq()) };
    // reintento con el mismo folio: no se vuelve a descontar
    if let Some(existing) = get_item(conn, "sales", &id) {
        return Ok(json!({"ok": true, "sale": existing, "duplicate": true}));
    }
    let timestamp = now_iso();
    let mut subtotal = 0.0;
    let mut profit = 0.0;
    for line in &items {
        let sku = clean_text(line.get("sku"));
        let product = get_item(conn, "products", &sku).ok_or_else(|| format!("Producto no encontrado: {}", sku))?;
        let qty = num_of(line.get("qty"));
        let price = num_of(product.get("price"));
        let cost = num_of(product.get("cost"));
        subtotal += price * qty;
        profit += (price - cost) * qty;
    }
    let discount = 0.0;
    let total = subtotal;
    let payments_input = payload.get("payments").and_then(|v| v.as_object()).cloned().unwrap_or_default();
    let mut payment_breakdown: serde_json::Map<String, Value> = serde_json::Map::new();
    let mut payments_sum = 0.0;
    for (k, v) in &payments_input {
        let amt = v.as_f64().unwrap_or(0.0);
        if amt > 0.0 {
            payment_breakdown.insert(k.clone(), json!((amt * 100.0).round() / 100.0));
            payments_sum += amt;
        }
    }
    if payment_breakdown.is_empty() {
        let pm = { let p = clean_text(payload.get("paymentMethod")); if p.is_empty() { "Efectivo".to_string() } else { p } };
        payment_breakdown.insert(pm, json!(total));
    } else if (payments_sum - total).abs() > 0.01 {
        return Err(format!("El pago (${:.2}) no coincide con el total (${:.2})", payments_sum, total));
    }
    let payment_method = if payment_breakdown.len() > 1 {
        "Mixto".to_string()
    } else {
        payment_breakdown.keys().next().cloned().unwrap_or_else(|| "Efectivo".to_string())
    };
    let items_json = serde_json::to_string(&items).unwrap_or_else(|_| "[]".to_string());
    let sale = json!({
        "id": id, "timestamp": timestamp, "itemsJson": items_json, "subtotal": subtotal,
        "discount": discount, "total": total, "paymentMethod": payment_method,
        "paymentBreakdown": Value::Object(payment_breakdown),
        "user": seller.to_string(), "notes": "", "profit": profit
    });
    let mut sale = sale;
    if terminal == "Celular" {
        sale["terminal"] = json!("Celular");
        sale["notes"] = json!("Venta desde celular");
    } else if terminal == "Panel" {
        sale["terminal"] = json!("Panel");
        sale["notes"] = json!("Venta desde el panel");
    }
    // Descuento: con la existencia del momento de cada producto. Desde v0.2.18 NO se
    // vende lo que no hay (el dueño lo pidio: el inventario nunca queda en negativo);
    // si un producto no alcanza se rechaza el ticket completo y no se toca nada.
    let short = stock_shortages(conn, &items);
    if !short.is_empty() { return Err(short_message(&short)); }
    let negative: Vec<Value> = vec![];
    let mut made_moves: Vec<Value> = vec![];
    all_or_nothing(conn, || {
        // se revisa otra vez dentro de la misma operacion
        let short = stock_shortages(conn, &items);
        if !short.is_empty() { return Err(short_message(&short)); }
        for line in &items {
            let sku = clean_text(line.get("sku"));
            let product = get_item(conn, "products", &sku).ok_or_else(|| format!("Producto no encontrado: {}", sku))?;
            let qty = num_of(line.get("qty"));
            let before = num_of(product.get("stock"));
            let after = before - qty;
            // v0.2.23: con lotes, sale primero "Sin lote" y luego el que caduca antes; nunca uno caducado
            let lots = lots_take(conn, &product, qty, "", false)?;
            patch_item(conn, "products", &sku, &json!({"stock": after}))?;
            lots_check(conn, &sku, &clean_text(product.get("name")), after)?;
            let mov_id = format!("MOV-{}-{}-{}", now_millis(), next_seq(), sku);
            let cost = num_of(product.get("cost"));
            let mut mov = json!({
                "id": mov_id, "timestamp": timestamp, "type": "venta", "sku": sku,
                "productName": clean_text(product.get("name")),
                "quantity": -qty, "stockBefore": before, "stockAfter": after,
                "unitCost": cost, "totalCost": -cost * qty,
                "reason": "Venta POS", "reference": id, "user": seller.to_string(), "notes": ""
            });
            if !lots.is_empty() { mov["lots"] = json!(lots); }
            create_item(conn, "moves", &mov_id, &mov)?;
            made_moves.push(mov);
        }
        create_item(conn, "sales", &id, &sale)
    })?;
    // v0.2.24: lo que cambio con esta venta (ya guardado), para que la pantalla se
    // actualice sin volver a cargar todo: productos vendidos, sus movimientos y sus lotes.
    let skus: Vec<String> = items.iter().map(|l| clean_text(l.get("sku"))).collect();
    let products: Vec<Value> = skus.iter().filter_map(|k| get_item(conn, "products", k)).collect();
    let lots: Vec<Value> = skus.iter().flat_map(|k| lots_all_of(conn, k)).filter(|l| num_of(l.get("qty")) > LOT_EPS).collect();
    Ok(json!({"ok": true, "sale": sale, "negativeStock": negative, "products": products, "moves": made_moves, "lots": lots, "lotSkus": skus}))
}

fn op_cancel_sale(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    let mut admin_user = user.clone();
    if assert_role(&user, &["admin", "encargado"]).is_err() {
        let admin_input = payload.get("admin")
            .ok_or_else(|| "No autorizado".to_string())?;
        if clean_text(admin_input.get("username")).is_empty() {
            return Err("No autorizado".into());
        }
        admin_user = verify_supervisor(conn, admin_input)?;
    }
    let id = clean_text(payload.get("id"));
    if id.is_empty() { return Err("Falta la venta a cancelar".into()); }
    let sales = list_items(conn, "sales");
    let sale = sales.iter().find(|s| clean_text(s.get("id")) == id).cloned()
        .ok_or_else(|| "Venta no encontrada".to_string())?;
    if truthy_opt(sale.get("cancelled")) {
        return Err("Esta venta ya habia sido cancelada".into());
    }
    let items: Vec<Value> = serde_json::from_str(&clean_text(sale.get("itemsJson"))).unwrap_or_default();
    if items.is_empty() {
        return Err("Esta venta no tiene productos que revertir".into());
    }
    let mut restored: Vec<Value> = vec![];
    let mut skipped: Vec<String> = vec![];
    let timestamp = now_iso();
    // v0.2.23: lotes de donde salio cada producto (para regresarlos al mismo lote)
    let sale_moves = moves_of_sale(conn, &id);
    // devolver inventario y marcar la venta cancelada: todo junto o nada
    all_or_nothing(conn, || {
        for line in &items {
            let sku = clean_text(line.get("sku"));
            let qty = num_of(line.get("qty"));
            if let Some(product) = get_item(conn, "products", &sku) {
                let before = num_of(product.get("stock"));
                let after = before + qty;
                let lots: Vec<Value> = sale_moves.iter()
                    .filter(|m| clean_text(m.get("sku")) == sku)
                    .flat_map(|m| lots_in(m.get("lots")))
                    .collect();
                lots_return(conn, &sku, &lots)?;
                patch_item(conn, "products", &sku, &json!({"stock": after}))?;
                lots_check(conn, &sku, &clean_text(product.get("name")), after)?;
                let mov_id = format!("MOV-DEV-{}-{}-{}", now_millis(), next_seq(), sku);
                let cost = num_of(product.get("cost"));
                let mut mov = json!({
                    "id": mov_id, "timestamp": timestamp, "type": "devolucion_venta", "sku": sku,
                    "productName": clean_text(line.get("name")),
                    "quantity": qty, "stockBefore": before, "stockAfter": after,
                    "unitCost": cost, "totalCost": cost * qty,
                    "reason": format!("Cancelacion de venta {}", id), "reference": id,
                    "user": display_or_username(&user), "authorizedBy": display_or_username(&admin_user), "notes": ""
                });
                if !lots.is_empty() { mov["lots"] = json!(lots); }
                create_item(conn, "moves", &mov_id, &mov)?;
                restored.push(json!({"sku": sku, "qty": qty}));
            } else {
                // el producto ya no existe en el catalogo (fue eliminado despues de la venta):
                // no hay a donde devolver la existencia, se deja constancia y se continua.
                skipped.push(sku);
            }
        }
        patch_item(conn, "sales", &id, &json!({
            "cancelled": true,
            "cancelledAt": timestamp,
            "cancelledBy": display_or_username(&user),
            "cancelledAuthorizedBy": display_or_username(&admin_user)
        }))?;
        Ok(())
    })?;
    Ok(json!({"ok": true, "restored": restored, "skippedSkus": skipped}))
}

fn op_sync_batch(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    assert_role(&user, &["admin", "encargado", "cajero"])?;
    let items = payload.get("items").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let mut results = vec![];
    for item in items {
        let op = clean_text(item.get("op"));
        if op == "checkout" {
            let sub_payload = item.get("payload").cloned().unwrap_or_else(|| json!({}));
            match op_checkout(conn, sessions, token, &sub_payload) {
                Ok(v) => results.push(v),
                Err(e) => results.push(json!({"ok": false, "error": e})),
            }
        } else {
            results.push(json!({"ok": false, "error": "Operacion de cola no soportada"}));
        }
    }
    Ok(json!({"ok": true, "results": results}))
}

fn dispatch(op: &str, payload: &Value, token: &str, conn: &Connection, sessions: &mut HashMap<String, Session>) -> Result<Value, String> {
    // Servicio suspendido (licencia vencida con el bloqueo encendido): se detienen ventas y
    // cambios; se puede entrar, consultar, hacer el corte y meter el codigo de desbloqueo.
    if BLOCKED_WHEN_SUSPENDED.contains(&op) {
        ensure_not_blocked(conn)?;
    }
    match op {
        "bootstrap" => op_bootstrap(conn),
        "setup_admin" => op_setup_admin(conn, payload),
        "login" => op_login(conn, sessions, payload),
        "logout" => Ok(op_logout(sessions, token)),
        "data" => op_data(conn, sessions, token),
        "save_user" => op_save_user(conn, sessions, token, payload),
        "delete_user" => op_delete_user(conn, sessions, token, payload),
        "save_settings" => op_save_settings(conn, sessions, token, payload),
        "save_role_permissions" => op_save_role_permissions(conn, sessions, token, payload),
        "save_catalog" => op_save_catalog(conn, sessions, token, payload),
        "delete_catalog" => op_delete_catalog(conn, sessions, token, payload),
        "save_product" => op_save_product(conn, sessions, token, payload),
        "delete_product" => op_delete_product(conn, sessions, token, payload),
        "movement" => op_movement(conn, sessions, token, payload),
        "delete_movement" => op_delete_movement(conn, sessions, token, payload),
        "count" => op_count(conn, sessions, token, payload),
        "checkout" => op_checkout(conn, sessions, token, payload),
        "cancel_sale" => op_cancel_sale(conn, sessions, token, payload),
        "sync_batch" => op_sync_batch(conn, sessions, token, payload),
        "history" => op_history(conn, sessions, token, payload),
        "license_status" => Ok(license_status(conn)),
        "remote_sync" => op_remote_sync(conn, sessions, token, payload),
        "product_kardex" => op_product_kardex(conn, sessions, token, payload),
        "apply_unlock_code" => op_apply_unlock_code(conn, sessions, token, payload),
        "inventory_diagnostics" => op_inventory_diagnostics(conn, sessions, token, payload),
        "open_cash_register" => op_open_cash_register(conn, sessions, token, payload),
        "cash_cut" => op_cash_cut(conn, sessions, token, payload),
        "lan_status" => op_lan_status(conn, sessions, token),
        "pharmacy_status" => op_pharmacy_status(conn, sessions, token),
        "pharmacy_set" => op_pharmacy_set(conn, sessions, token, payload),
        "lan_set" => op_lan_set(conn, sessions, token, payload),
        _ => Ok(json!({"ok": false, "error": "Operacion no reconocida"})),
    }
}

#[tauri::command]
fn backend_call(
    op: String,
    payload: Value,
    session_token: String,
    db: tauri::State<DbConn>,
    sessions: tauri::State<SessionStore>,
) -> Value {
    let conn = match db.0.lock() {
        Ok(c) => c,
        Err(_) => return json!({"ok": false, "error": "Error de base de datos local"}),
    };
    let mut sess = match sessions.0.lock() {
        Ok(s) => s,
        Err(_) => return json!({"ok": false, "error": "Error de sesion"}),
    };
    match dispatch(&op, &payload, &session_token, &conn, &mut sess) {
        Ok(v) => v,
        Err(msg) => json!({"ok": false, "error": msg}),
    }
}

fn init_db(conn: &Connection) {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS store_data (
            store TEXT NOT NULL,
            id TEXT NOT NULL,
            data TEXT NOT NULL,
            PRIMARY KEY (store, id)
        )",
        [],
    )
    .expect("no se pudo crear la tabla store_data");
    // v0.2.12: cola de envio a la nube. Solo se agrega; no toca los datos existentes.
    conn.execute(
        "CREATE TABLE IF NOT EXISTS outbox (
            store TEXT NOT NULL,
            id TEXT NOT NULL,
            version INTEGER NOT NULL DEFAULT 1,
            tombstone TEXT,
            PRIMARY KEY (store, id)
        )",
        [],
    )
    .expect("no se pudo crear la tabla outbox");
    // v0.2.13: indice por fecha para leer historial por rango sin revisar todas las filas.
    // Solo se agrega; no cambia ningun dato. La expresion debe ser IGUAL a la de list_items_between.
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_store_data_fecha ON store_data (store, json_extract(data, '$.timestamp'))",
        [],
    )
    .ok();
}

// ---------- nube (Supabase): registro de la caja, envio y latido ----------
//
// La caja se registra una vez con su license_key y recibe un token secreto propio
// (la license_key sola no basta: se puede adivinar). Un hilo en segundo plano envia
// la cola (outbox) con la RPC pos_push y manda un latido cada minuto. La base local
// NUNCA queda bloqueada mientras se usa la red: se toma el candado solo para leer o
// para marcar lo enviado. Si no hay internet, todo se queda en la cola local.

const SUPABASE_URL: &str = "https://qizccncdyhzxeltwzjni.supabase.co/rest/v1";
const SUPABASE_KEY: &str = "sb_publishable_yrmAdp65Ai2IzEnTQkMVeA_zT_qeLSA";
const PUSH_BATCH: usize = 300;
const HEARTBEAT_SECS: i64 = 60;
const DEFAULT_STORE_TITLE: &str = "Tienda de Conveniencia";

// Para despertar al hilo de envio en cuanto hay algo nuevo en la cola.
// (bool = hay trabajo, bool = forzar latido)
static CLOUD_WAKE: OnceLock<(Mutex<(bool, bool)>, Condvar)> = OnceLock::new();
// Un solo envio a la vez.
static CLOUD_STEP: Mutex<()> = Mutex::new(());

fn cloud_wake() -> &'static (Mutex<(bool, bool)>, Condvar) {
    CLOUD_WAKE.get_or_init(|| (Mutex::new((false, false)), Condvar::new()))
}

fn wake_cloud_worker(force_heartbeat: bool) {
    let (m, c) = cloud_wake();
    if let Ok(mut f) = m.lock() {
        f.0 = true;
        f.1 = f.1 || force_heartbeat;
    }
    c.notify_all();
}

// Espera hasta `timeout` o hasta que alguien despierte al hilo. Devuelve si hay que forzar el latido.
fn wait_cloud_worker(timeout: Duration) -> bool {
    let (m, c) = cloud_wake();
    let guard = match m.lock() { Ok(g) => g, Err(_) => return false };
    let (mut guard, _) = match c.wait_timeout_while(guard, timeout, |f| !f.0) {
        Ok(r) => r,
        Err(_) => return false,
    };
    let force = guard.1;
    *guard = (false, false);
    force
}

fn cloud_state(conn: &Connection) -> Value {
    get_item(conn, "cloud", "device").unwrap_or_else(|| json!({}))
}

fn save_cloud_state(conn: &Connection, patch: &Value) {
    patch_item(conn, "cloud", "device", patch).ok();
}

fn assigned_store_title(conn: &Connection) -> String {
    let t = clean_text(read_settings(conn).get("storeTitle"));
    if t == DEFAULT_STORE_TITLE { String::new() } else { t }
}

// Nombre de la caja en la nube: el nombre de la tienda cuando ya se asigno;
// mientras tanto, el nombre de Windows del equipo.
fn cloud_device_name(store_title: &str) -> String {
    if !store_title.is_empty() {
        return store_title.chars().take(80).collect();
    }
    let host = std::env::var("COMPUTERNAME").unwrap_or_default();
    if host.trim().is_empty() { "Caja".to_string() } else { host.trim().to_string() }
}

fn rpc_call(name: &str, args: &Value) -> Result<Value, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .post(format!("{}/rpc/{}", SUPABASE_URL, name))
        .header("apikey", SUPABASE_KEY)
        .header("Content-Type", "application/json")
        .json(args)
        .send()
        .map_err(|_| "Sin conexion con la nube".to_string())?;
    let status = resp.status();
    let text = resp.text().unwrap_or_default();
    if !status.is_success() {
        let msg = serde_json::from_str::<Value>(&text)
            .ok()
            .map(|v| clean_text(v.get("message")))
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| format!("La nube respondio {}", status));
        return Err(msg);
    }
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

// ----- conversion de registros locales al formato de la nube -----
// Solo se copian los campos listados. Contrasenas, hashes, salt y pin NUNCA salen.

fn opt_text(v: Option<&Value>) -> Value {
    let t = clean_text(v);
    if t.is_empty() { Value::Null } else { json!(t) }
}

fn cloud_product(p: &Value) -> Value {
    json!({
        "internal_id": clean_text(p.get("sku")),
        "barcode": opt_text(p.get("barcode")),
        "name": opt_text(p.get("name")),
        "category": opt_text(p.get("category")),
        "presentation": opt_text(p.get("presentation")),
        "supplier": opt_text(p.get("supplier")),
        "unit": opt_text(p.get("unit")),
        "cost": num_of(p.get("cost")),
        "price": num_of(p.get("price")),
        "stock": num_of(p.get("stock")),
        "min_stock": num_of(p.get("minStock")),
        "description": opt_text(p.get("description")),
        "active": not_false(p.get("active"))
    })
}

// Catalogo para la nube: lo comun en columnas y lo propio de cada tipo en `data`
fn cloud_catalog(kind: &str, id: &str, c: &Value) -> Value {
    let mut data = json!({});
    for k in ["description", "abbreviation", "phone", "notes"] {
        if let Some(v) = c.get(k) { data[k] = json!(clean_text(Some(v))); }
    }
    json!({
        "kind": kind, "id": id, "name": clean_text(c.get("name")),
        "active": not_false(c.get("active")),
        "sort_order": c.get("sortOrder").and_then(|v| v.as_f64()),
        "data": data
    })
}

fn cloud_user(u: &Value) -> Value {
    // si el nombre quedo igual al PIN (usuario creado sin nombre), no se envia
    let name = clean_text(u.get("displayName"));
    let name = if name.is_empty() || name == clean_text(u.get("username")) { "Usuario sin nombre".to_string() } else { name };
    json!({
        "username": clean_text(u.get("uid")),
        "display_name": name,
        "role": opt_text(u.get("role")),
        "active": not_false(u.get("active"))
    })
}

fn cloud_movement(m: &Value) -> Value {
    json!({
        "id": clean_text(m.get("id")),
        "ts": opt_text(m.get("timestamp")),
        "type": opt_text(m.get("type")),
        "internal_id": opt_text(m.get("sku")),
        "product_name": opt_text(m.get("productName")),
        "quantity": m.get("quantity").cloned().unwrap_or(Value::Null),
        "stock_before": m.get("stockBefore").cloned().unwrap_or(Value::Null),
        "stock_after": m.get("stockAfter").cloned().unwrap_or(Value::Null),
        "unit_cost": m.get("unitCost").cloned().unwrap_or(Value::Null),
        "total_cost": m.get("totalCost").cloned().unwrap_or(Value::Null),
        "reason": opt_text(m.get("reason")),
        "reference": opt_text(m.get("reference")),
        "user_name": opt_text(m.get("user")),
        "authorized_by": opt_text(m.get("authorizedBy")),
        "notes": opt_text(m.get("notes"))
    })
}

fn cloud_cut(c: &Value) -> Value {
    json!({
        "id": clean_text(c.get("id")),
        "type": opt_text(c.get("type")),
        "ts": opt_text(c.get("timestamp")),
        "period_start": opt_text(c.get("periodStart")),
        "period_end": opt_text(c.get("periodEnd")),
        "opening_amount": num_of(c.get("openingAmount")),
        "total": num_of(c.get("total")),
        "sales_count": num_of(c.get("salesCount")),
        "payments": c.get("payments").cloned().unwrap_or_else(|| json!({})),
        "cashier": opt_text(c.get("user")),
        "notes": opt_text(c.get("notes")),
        "detail": c.clone()
    })
}

fn cloud_sale(conn: &Connection, s: &Value) -> Value {
    let lines: Vec<Value> = serde_json::from_str(&clean_text(s.get("itemsJson"))).unwrap_or_default();
    let items: Vec<Value> = lines
        .iter()
        .map(|l| {
            let sku = clean_text(l.get("sku"));
            // las ventas viejas pueden no traer codigo o costo en la linea: se completa con el producto
            let needs_product = clean_text(l.get("barcode")).is_empty() || l.get("cost").is_none() || l.get("name").is_none();
            let product = if needs_product { get_item(conn, "products", &sku) } else { None };
            let from = |k: &str| l.get(k).filter(|v| !clean_text(Some(v)).is_empty()).or_else(|| product.as_ref().and_then(|p| p.get(k)));
            json!({
                "internal_id": sku,
                "barcode": opt_text(from("barcode")),
                "name": opt_text(from("name")),
                "qty": num_of(l.get("qty")),
                "price": from("price").cloned().unwrap_or(Value::Null),
                "cost": from("cost").cloned().unwrap_or(Value::Null)
            })
        })
        .collect();
    json!({
        "id": clean_text(s.get("id")),
        "ts": opt_text(s.get("timestamp")),
        "subtotal": num_of(s.get("subtotal")),
        "discount": num_of(s.get("discount")),
        "total": num_of(s.get("total")),
        "payment_method": opt_text(s.get("paymentMethod")),
        "payment_breakdown": s.get("paymentBreakdown").cloned().unwrap_or_else(|| json!({})),
        "cashier": opt_text(s.get("user")),
        "profit": num_of(s.get("profit")),
        "notes": opt_text(s.get("notes")),
        "cancelled": truthy_opt(s.get("cancelled")),
        "cancelled_at": opt_text(s.get("cancelledAt")),
        "cancelled_by": opt_text(s.get("cancelledBy")),
        "cancelled_authorized_by": opt_text(s.get("cancelledAuthorizedBy")),
        "items": items
    })
}

// Arma un envio con lo que hay en la cola. Devuelve el lote y las claves (store, id, version)
// para marcarlas como enviadas solo si Supabase confirma.
fn build_push_batch(conn: &Connection, limit: usize) -> (Value, Vec<(String, String, i64)>) {
    let mut keys: Vec<(String, String, i64, Option<String>)> = vec![];
    if let Ok(mut stmt) = conn.prepare("SELECT store, id, version, tombstone FROM outbox ORDER BY rowid LIMIT ?1") {
        if let Ok(rows) = stmt.query_map(params![limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))) {
            keys = rows.filter_map(|r| r.ok()).collect();
        }
    }
    let mut batch = json!({
        "at": now_iso(), "products": [], "sales": [], "movements": [], "cash_cuts": [], "users": [], "catalogs": []
    });
    let push = |batch: &mut Value, kind: &str, row: Value| {
        if let Some(a) = batch.get_mut(kind).and_then(|v| v.as_array_mut()) { a.push(row); }
    };
    for (store, id, _, tombstone) in &keys {
        let current = get_item(conn, store, id);
        let (record, deleted) = match (&current, tombstone) {
            (Some(r), _) => (r.clone(), false),
            (None, Some(t)) => (serde_json::from_str::<Value>(t).unwrap_or_else(|_| json!({})), true),
            (None, None) => (json!({}), true),
        };
        let mark = |mut v: Value| { if deleted { v["deleted"] = json!(true); } v };
        match store.as_str() {
            "products" => { let mut v = cloud_product(&record); v["internal_id"] = json!(id); push(&mut batch, "products", mark(v)); }
            // el usuario viaja con su identificador interno (sin el, no se envia). Un borrado
            // cuyo identificador sigue vivo es un cambio de PIN: no se manda como baja.
            "users" => {
                let uid = clean_text(record.get("uid"));
                let still_alive = deleted && list_items(conn, "users").iter().any(|u| clean_text(u.get("uid")) == uid);
                if !uid.is_empty() && !still_alive { push(&mut batch, "users", mark(cloud_user(&record))); }
            }
            "moves" => { let mut v = cloud_movement(&record); v["id"] = json!(id); push(&mut batch, "movements", mark(v)); }
            // ventas y cortes nunca se borran en la caja
            "sales" if !deleted => push(&mut batch, "sales", cloud_sale(conn, &record)),
            "cash_cuts" if !deleted => push(&mut batch, "cash_cuts", cloud_cut(&record)),
            // permisos efectivos: los guardados o, si nunca se cambiaron, los de fabrica
            "role_permissions" => { batch["role_permissions"] = read_role_permissions(conn); }
            st => {
                if let Some((_, kind)) = CATALOG_STORES.iter().find(|(s, _)| *s == st) {
                    push(&mut batch, "catalogs", mark(cloud_catalog(kind, id, &record)));
                }
            }
        }
    }
    (batch, keys.into_iter().map(|(s, i, v, _)| (s, i, v)).collect())
}

fn ack_push_batch(conn: &Connection, keys: &[(String, String, i64)]) {
    for (store, id, version) in keys {
        conn.execute(
            "DELETE FROM outbox WHERE store = ?1 AND id = ?2 AND version = ?3",
            params![store, id, version],
        )
        .ok();
    }
}

fn active_session_user(app: &tauri::AppHandle) -> String {
    let now = now_millis();
    app.state::<SessionStore>()
        .0
        .lock()
        .ok()
        .and_then(|s| {
            s.values()
                .filter(|x| x.expires_at > now)
                .max_by_key(|x| x.expires_at)
                .map(|x| x.username.clone())
        })
        .unwrap_or_default()
}

fn with_db<T>(app: &tauri::AppHandle, f: impl FnOnce(&Connection) -> T) -> Option<T> {
    let db = app.state::<DbConn>();
    let conn = db.0.lock().ok()?;
    Some(f(&conn))
}

// Un ciclo completo: registrar si hace falta, latido si toca y vaciar la cola.
// Devuelve Ok si se pudo hablar con la nube.
// ---------- ordenes desde el panel web (Fase 4) ----------
// La web nunca escribe en esta base: deja una orden en la nube, esta caja la baja, la
// valida y la aplica. Solo se editan datos del producto; la existencia NUNCA.

// (campo en la orden, campo local, nombre para mostrar)
const REMOTE_PRODUCT_FIELDS: [(&str, &str, &str); 5] = [
    ("cost", "cost", "costo"),
    ("price", "price", "precio"),
    ("name", "name", "nombre"),
    ("category", "category", "categoría"),
    ("min_stock", "minStock", "mínimo"),
];

fn remote_field_equal(local_key: &str, current: &Value, wanted: Option<&Value>) -> bool {
    let cur = current.get(local_key);
    if matches!(local_key, "name" | "category") {
        clean_text(cur) == clean_text(wanted)
    } else {
        (num_of(cur) - num_of(wanted)).abs() < 0.005
    }
}

// Devuelve Ok(true) si cambio el producto y Ok(false) si la orden ya estaba aplicada
// (se fue la luz o el internet despues de aplicar y antes de avisar a la nube).
fn apply_product_edit(conn: &Connection, payload: &Value) -> Result<bool, String> {
    let sku = clean_text(payload.get("internal_id"));
    let after = payload.get("after").and_then(|v| v.as_object()).filter(|m| !m.is_empty())
        .ok_or("La orden no trae cambios")?;
    let before = payload.get("before").cloned().unwrap_or_else(|| json!({}));
    let fields: Vec<_> = after.keys().map(|k| REMOTE_PRODUCT_FIELDS.iter().find(|f| f.0 == k).ok_or_else(|| format!("Campo no permitido: {}", k))).collect::<Result<_, _>>()?;
    let current = get_item(conn, "products", &sku).ok_or("El producto ya no existe en la caja")?;

    if fields.iter().all(|f| remote_field_equal(f.1, &current, after.get(f.0))) {
        return Ok(false);
    }
    // Nunca se pisa lo que la tienda cambio mientras la orden esperaba
    for f in &fields {
        if !remote_field_equal(f.1, &current, before.get(f.0)) {
            return Err(format!("El {} cambió en la caja mientras el cambio esperaba", f.2));
        }
    }
    let mut patch = serde_json::Map::new();
    for f in &fields {
        let v = after.get(f.0).unwrap();
        if matches!(f.1, "name" | "category") {
            let text = clean_text(Some(v));
            if text.is_empty() { return Err(format!("El {} no puede quedar vacío", f.2)); }
            if f.1 == "category" && !list_items(conn, "categories").iter().any(|c| clean_text(c.get("name")).to_lowercase() == text.to_lowercase()) {
                return Err("Esa categoría no existe en la caja".into());
            }
            patch.insert(f.1.to_string(), json!(text));
        } else {
            let n = v.as_f64().filter(|n| n.is_finite() && *n >= 0.0).ok_or_else(|| format!("El {} no es válido", f.2))?;
            patch.insert(f.1.to_string(), json!(n));
            if f.1 == "cost" || f.1 == "price" {
                let (iva, without) = iva_parts(n);
                let (k_iva, k_wo) = if f.1 == "cost" { ("costIva", "costWithoutIva") } else { ("priceIva", "priceWithoutIva") };
                patch.insert(k_iva.to_string(), json!(iva));
                patch.insert(k_wo.to_string(), json!(without));
            }
        }
    }
    patch_item(conn, "products", &sku, &Value::Object(patch))?;
    let updated = get_item(conn, "products", &sku).unwrap_or_else(|| current.clone());
    record_product_edit(conn, &current, &updated, &panel_user(payload))?;
    Ok(true)
}

// Quien pidio el cambio (lo pone la nube con el correo de la sesion, no el navegador)
fn panel_user(payload: &Value) -> String {
    let by = clean_text(payload.get("by"));
    if by.is_empty() { "Panel".to_string() } else { format!("Panel: {}", by) }
}

// Entrada o salida pedida desde el panel. SIEMPRE suma o resta (nunca fija la
// existencia), asi no se pisan las ventas que la caja hizo mientras la orden esperaba.
// El movimiento lleva el id de la orden: si la orden llega dos veces, no cuenta doble.
fn apply_stock_move(conn: &Connection, cmd_id: &str, payload: &Value) -> Result<bool, String> {
    if cmd_id.is_empty() { return Err("La orden no trae identificador".into()); }
    let id = format!("MOV-PANEL-{}", cmd_id);
    if get_item(conn, "moves", &id).is_some() { return Ok(false); }
    let sku = clean_text(payload.get("internal_id"));
    let product = get_item(conn, "products", &sku).ok_or("El producto ya no existe en la caja")?;
    let mtype = clean_text(payload.get("type"));
    if !["entrada_compra", "salida_manual", "merma"].contains(&mtype.as_str()) {
        return Err(format!("Tipo de movimiento no permitido: {}", mtype));
    }
    let qty = payload.get("quantity").and_then(|v| v.as_f64())
        .filter(|n| n.is_finite() && *n > 0.0 && *n <= 100000.0)
        .ok_or("La cantidad no es válida")?;
    let reason = clean_text(payload.get("reason"));
    if reason.is_empty() { return Err("Falta el motivo del movimiento".into()); }
    let delta = if mtype == "entrada_compra" { qty } else { -qty };
    let before = num_of(product.get("stock"));
    let after = before + delta;
    // v0.2.18: la existencia nunca baja de 0 (tambien desde el panel y al deshacer una entrada)
    if delta < 0.0 && after < -1e-9 {
        return Err(format!("No hay existencia suficiente en la caja: \"{}\" tiene {} y la orden saca {}.", clean_text(product.get("name")), fmt_qty(before.max(0.0)), fmt_qty(qty)));
    }
    let cost = num_of(product.get("cost"));
    // v0.2.23: una salida o merma desde el panel saca del lote que caduca primero
    let lots = if delta < 0.0 { lots_take(conn, &product, -delta, "", true)? } else { vec![] };
    patch_item(conn, "products", &sku, &json!({"stock": after}))?;
    lots_check(conn, &sku, &clean_text(product.get("name")), after)?;
    let mut rec = json!({
        "id": id, "timestamp": now_iso(), "type": mtype, "sku": sku,
        "productName": clean_text(product.get("name")),
        "quantity": delta, "stockBefore": before, "stockAfter": after,
        "unitCost": cost, "totalCost": delta * cost,
        "reason": reason, "reference": clean_text(payload.get("reference")),
        "user": panel_user(payload), "authorizedBy": "", "notes": "Desde el panel"
    });
    if !lots.is_empty() { rec["lots"] = json!(lots); }
    create_item(conn, "moves", &id, &rec)?;
    Ok(true)
}

// Ocultar o volver a mostrar un producto en la venta. No borra nada.
fn apply_product_active(conn: &Connection, payload: &Value) -> Result<bool, String> {
    let sku = clean_text(payload.get("internal_id"));
    let product = get_item(conn, "products", &sku).ok_or("El producto ya no existe en la caja")?;
    let active = payload.get("active").and_then(|v| v.as_bool()).ok_or("La orden no dice si activar o desactivar")?;
    if not_false(product.get("active")) == active { return Ok(false); }
    patch_item(conn, "products", &sku, &json!({"active": active}))?;
    let mut updated = product.clone();
    updated["active"] = json!(active);
    record_product_edit(conn, &product, &updated, &panel_user(payload))?;
    Ok(true)
}

// Alta de un producto desde el panel. Nace con existencia 0 (la existencia se agrega con
// una entrada) y con un identificador interno que sale de la orden, asi que una orden
// repetida no crea dos productos. El codigo de barras debe ser unico (con o sin ceros).
fn apply_product_create(conn: &Connection, cmd_id: &str, payload: &Value) -> Result<bool, String> {
    let hex: String = cmd_id.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if hex.len() < 32 { return Err("La orden no trae identificador".into()); }
    let sku = format!("PW{}", hex.to_uppercase());
    if get_item(conn, "products", &sku).is_some() { return Ok(false); }
    let barcode = clean_text(payload.get("barcode"));
    let wanted = norm_code(&barcode);
    if wanted.is_empty() { return Err("El código de barras es obligatorio".into()); }
    if let Some(dup) = list_items(conn, "products").iter().find(|p| norm_code(&clean_text(p.get("barcode"))) == wanted) {
        return Err(format!("Ese código de barras ya es de \"{}\" en la caja", clean_text(dup.get("name"))));
    }
    let name = clean_text(payload.get("name"));
    if name.is_empty() { return Err("El nombre no puede quedar vacío".into()); }
    let category = clean_text(payload.get("category"));
    let cat = list_items(conn, "categories").into_iter()
        .find(|c| clean_text(c.get("name")).to_lowercase() == category.to_lowercase())
        .ok_or("Esa categoría no existe en la caja")?;
    let money_of = |k: &str, label: &str| payload.get(k).and_then(|v| v.as_f64())
        .filter(|n| n.is_finite() && *n >= 0.0).ok_or_else(|| format!("El {} no es válido", label));
    let cost = money_of("cost", "costo")?;
    let price = money_of("price", "precio")?;
    let min = money_of("min_stock", "mínimo")?;
    let (cost_iva, cost_wo) = iva_parts(cost);
    let (price_iva, price_wo) = iva_parts(price);
    let record = json!({
        "sku": sku, "barcode": barcode, "name": name,
        "category": clean_text(cat.get("name")),
        "presentation": "", "supplier": "", "unit": "pieza",
        "cost": cost, "price": price,
        "costIva": cost_iva, "priceIva": price_iva,
        "costWithoutIva": cost_wo, "priceWithoutIva": price_wo,
        "stock": 0.0, "minStock": min, "description": "", "active": true
    });
    create_item(conn, "products", &sku, &record)?;
    record_product_note(conn, "alta_producto", &record, 0.0, 0.0, &panel_user(payload), "Alta de producto desde el panel", "")?;
    Ok(true)
}

// Alta o edicion de un usuario de la caja desde el panel (v0.2.17). El PIN llega aparte
// (la nube lo guarda donde el gestor no lo ve y lo borra al aplicar) y aqui solo se
// guarda su hash. Nunca deja la caja sin un administrador activo.
fn apply_user_save(conn: &Connection, cmd_id: &str, payload: &Value) -> Result<bool, String> {
    if cmd_id.is_empty() { return Err("La orden no trae identificador".into()); }
    let users = list_items(conn, "users");
    if users.iter().any(|u| clean_text(u.get("panelCmd")) == cmd_id) { return Ok(false); }
    let uid = clean_text(payload.get("uid"));
    let name = clean_text(payload.get("display_name"));
    if name.is_empty() { return Err("El nombre no puede quedar vacío".into()); }
    if name.chars().count() > 80 { return Err("El nombre es demasiado largo".into()); }
    let role = clean_text(payload.get("role")).to_lowercase();
    if !["admin", "encargado", "cajero"].contains(&role.as_str()) { return Err("Rol no reconocido".into()); }
    let pin = clean_text(payload.get("pin"));
    if !pin.is_empty() && (!is_username(&pin) || pin.len() > 12) {
        return Err("El PIN debe tener de 4 a 12 números".into());
    }
    if !pin.is_empty() && name == pin { return Err("El nombre no puede ser igual al PIN".into()); }
    let active = payload.get("active").and_then(|v| v.as_bool());
    let by = panel_user(payload);
    if uid.is_empty() {
        if pin.is_empty() { return Err("Falta el PIN del usuario nuevo".into()); }
        if users.iter().any(|u| clean_text(u.get("username")) == pin) { return Err("Ese PIN ya lo usa otro usuario de la caja".into()); }
        let salt = random_text();
        create_item(conn, "users", &pin, &json!({
            "username": pin, "displayName": name, "passwordHash": hash_password(&pin, &salt), "salt": salt,
            "role": role, "pin": "", "uid": new_user_uid(), "active": active.unwrap_or(true),
            "createdAt": now_iso(), "lastLogin": "", "panelCmd": cmd_id, "panelBy": by
        }))?;
    } else {
        let cur = users.iter().find(|u| clean_text(u.get("uid")) == uid).cloned().ok_or("Ese usuario ya no existe en la caja")?;
        // lo que vio el panel debe seguir igual en la caja
        let old = payload.get("old").cloned().unwrap_or_else(|| json!({}));
        let changed_here = (old.get("display_name").is_some() && clean_text(old.get("display_name")) != clean_text(cur.get("displayName")))
            || (old.get("role").is_some() && clean_text(old.get("role")) != clean_text(cur.get("role")))
            || (old.get("active").and_then(|v| v.as_bool()).is_some_and(|a| a != not_false(cur.get("active"))));
        if changed_here { return Err("Ese usuario cambió en la caja mientras la orden esperaba; vuelve a intentarlo".into()); }
        let old_username = clean_text(cur.get("username"));
        let new_username = if pin.is_empty() { old_username.clone() } else { pin.clone() };
        if new_username != old_username && users.iter().any(|u| clean_text(u.get("username")) == new_username) {
            return Err("Ese PIN ya lo usa otro usuario de la caja".into());
        }
        let mut rec = cur.clone();
        rec["username"] = json!(new_username);
        rec["displayName"] = json!(name);
        rec["role"] = json!(role);
        if let Some(a) = active { rec["active"] = json!(a); }
        if !pin.is_empty() {
            let salt = random_text();
            rec["salt"] = json!(salt);
            rec["passwordHash"] = json!(hash_password(&pin, &salt));
        }
        rec["panelCmd"] = json!(cmd_id);
        rec["panelBy"] = json!(by);
        create_item(conn, "users", &new_username, &rec)?;
        if new_username != old_username { delete_item(conn, "users", &old_username)?; }
    }
    if !list_items(conn, "users").iter().any(|u| not_false(u.get("active")) && clean_text(u.get("role")) == "admin") {
        return Err("La caja quedaría sin ningún administrador activo".into());
    }
    Ok(true)
}

// Permisos por rol desde el panel. Solo encargado y cajero (admin siempre tiene todo).
fn apply_role_permissions(conn: &Connection, payload: &Value) -> Result<bool, String> {
    let after = payload.get("after").and_then(|v| v.as_object()).cloned().ok_or("La orden no trae los permisos")?;
    let before = payload.get("before").cloned().unwrap_or_else(|| json!({}));
    let current = read_role_permissions(conn);
    let mut next = current.clone();
    let mut differs = false;
    for (role, keys) in &after {
        if !PERM_ROLES.contains(&role.as_str()) { return Err(format!("Rol no permitido: {}", role)); }
        let keys = keys.as_object().ok_or("Permisos mal formados")?;
        for (key, val) in keys {
            if !PERM_KEYS.contains(&key.as_str()) { return Err(format!("Permiso no reconocido: {}", key)); }
            let v = val.as_bool().ok_or("Permisos mal formados")?;
            if current[role.as_str()][key.as_str()].as_bool() != Some(v) { differs = true; }
            next[role.as_str()][key.as_str()] = json!(v);
        }
    }
    if !differs { return Ok(false); }
    for (role, keys) in after.iter() {
        for key in keys.as_object().map(|k| k.keys().cloned().collect::<Vec<_>>()).unwrap_or_default() {
            if let Some(was) = before.get(role).and_then(|r| r.get(&key)).and_then(|v| v.as_bool()) {
                if current[role.as_str()][key.as_str()].as_bool() != Some(was) {
                    return Err("Los permisos cambiaron en la caja mientras la orden esperaba; vuelve a intentarlo".into());
                }
            }
        }
    }
    create_item(conn, "role_permissions", "current", &next)?;
    Ok(true)
}

// Campo del producto que guarda el nombre de cada catalogo
fn catalog_product_field(kind: &str) -> Option<&'static str> {
    match kind {
        "category" => Some("category"),
        "unit" => Some("unit"),
        "supplier" => Some("supplier"),
        "presentation" => Some("presentation"),
        _ => None,
    }
}

// Alta o edicion de un catalogo desde el panel. Al cambiar el nombre, tambien cambia
// ESE campo (y solo ese) en los productos que lo usan; precio, codigo y existencia no
// se tocan. Todo dentro de all_or_nothing: o queda el catalogo con sus productos o nada.
fn apply_catalog_save(conn: &Connection, cmd_id: &str, payload: &Value) -> Result<bool, String> {
    if cmd_id.is_empty() { return Err("La orden no trae identificador".into()); }
    let kind = clean_text(payload.get("kind"));
    let store = catalog_store(&kind).ok_or("Catálogo no reconocido")?;
    let field = catalog_product_field(&kind).ok_or("Catálogo no reconocido")?;
    let name = clean_text(payload.get("name"));
    if name.is_empty() { return Err("El nombre no puede quedar vacío".into()); }
    if name.chars().count() > 100 { return Err("El nombre es demasiado largo".into()); }
    let rows = list_items(conn, store);
    // la orden ya se aplico (se fue el internet antes de avisar a la nube)
    if rows.iter().any(|r| clean_text(r.get("panelCmd")) == cmd_id) { return Ok(false); }
    let id = clean_text(payload.get("id"));
    let current = if id.is_empty() { None } else { Some(get_item(conn, store, &id).ok_or("Ese registro ya no existe en la caja")?) };
    if let Some(dup) = rows.iter().find(|r| clean_text(r.get("name")).to_lowercase() == name.to_lowercase() && clean_text(r.get("id")) != id) {
        return Err(format!("Ya existe \"{}\" en ese catálogo de la caja", clean_text(dup.get("name"))));
    }
    let old_name = current.as_ref().map(|c| clean_text(c.get("name"))).unwrap_or_default();
    if current.is_some() {
        let expected = clean_text(payload.get("old_name"));
        if !expected.is_empty() && expected != old_name {
            return Err(format!("El nombre cambió en la caja (ahora es \"{}\"); vuelve a intentarlo", old_name));
        }
    }
    let mut record = current.clone().unwrap_or_else(|| json!({}));
    let new_id = if id.is_empty() {
        let base = slug(&name);
        let base = if base.is_empty() { "catalogo".to_string() } else { base };
        if get_item(conn, store, &base).is_some() {
            let hex: String = cmd_id.chars().filter(|c| c.is_ascii_hexdigit()).take(8).collect();
            format!("{}-{}", base, hex.to_lowercase())
        } else { base }
    } else { id.clone() };
    record["id"] = json!(new_id);
    record["name"] = json!(name);
    if let Some(a) = payload.get("active").and_then(|v| v.as_bool()) { record["active"] = json!(a); }
    else if current.is_none() { record["active"] = json!(true); }
    if record.get("sortOrder").is_none() { record["sortOrder"] = json!((rows.len() + 1) as f64); }
    let extras: &[&str] = match kind.as_str() {
        "category" | "presentation" => &["description"],
        "unit" => &["abbreviation"],
        "supplier" => &["phone", "notes"],
        _ => &[],
    };
    for k in extras {
        if let Some(v) = payload.get(*k) {
            let t = clean_text(Some(v));
            if t.chars().count() > 300 { return Err("Un dato es demasiado largo".into()); }
            record[*k] = json!(t);
        }
    }
    if kind == "unit" && clean_text(record.get("abbreviation")).is_empty() { record["abbreviation"] = json!(name); }
    record["panelCmd"] = json!(cmd_id);
    record["panelBy"] = json!(panel_user(payload));
    create_item(conn, store, &new_id, &record)?;
    // cambio de nombre: los productos que usaban el nombre viejo pasan al nuevo (solo ese campo)
    if current.is_some() && !old_name.is_empty() && old_name != name {
        for p in list_items(conn, "products") {
            if clean_text(p.get(field)) == old_name {
                let sku = clean_text(p.get("sku"));
                if sku.is_empty() { continue; }
                patch_item(conn, "products", &sku, &json!({ field: name }))?;
            }
        }
    }
    Ok(true)
}

// Venta pedida desde el panel web. La caja pone los precios y revisa caja abierta y
// existencia igual que en una venta normal. El folio lleva el id de la orden: si la
// orden llega dos veces, la venta no se cobra ni se descuenta doble.
fn apply_sale_create(conn: &Connection, cmd_id: &str, payload: &Value) -> Result<bool, String> {
    if cmd_id.is_empty() { return Err("La orden no trae identificador".into()); }
    let id = format!("SALE-PANEL-{}", cmd_id);
    if get_item(conn, "sales", &id).is_some() { return Ok(false); }
    let pm = clean_text(payload.get("paymentMethod"));
    if !["Efectivo", "Tarjeta", "Transferencia"].contains(&pm.as_str()) {
        return Err(format!("Forma de pago no permitida: {}", pm));
    }
    let mut items: Vec<Value> = vec![];
    for line in payload.get("items").and_then(|v| v.as_array()).cloned().unwrap_or_default() {
        let sku = clean_text(line.get("sku"));
        let qty = line.get("qty").and_then(|v| v.as_f64()).filter(|n| n.is_finite() && *n > 0.0 && *n <= 10000.0)
            .ok_or("Hay una cantidad que no es válida")?;
        let product = get_item(conn, "products", &sku).ok_or("Un producto del ticket ya no existe en la caja")?;
        if product.get("active").and_then(|v| v.as_bool()) == Some(false) {
            return Err(format!("\"{}\" está desactivado en la caja", clean_text(product.get("name"))));
        }
        items.push(json!({
            "sku": sku, "barcode": clean_text(product.get("barcode")), "qty": qty,
            "name": clean_text(product.get("name")), "presentation": clean_text(product.get("presentation")),
            "price": num_of(product.get("price")), "cost": num_of(product.get("cost"))
        }));
    }
    if items.is_empty() { return Err("Ticket vacio".into()); }
    let sale_payload = json!({"id": id, "items": items, "paymentMethod": pm});
    checkout_core(conn, &panel_user(payload), &sale_payload, "Panel")?;
    Ok(true)
}

// Aplica una orden y dice como le fue: ("aplicado" | "rechazado", motivo)
fn apply_command(conn: &Connection, cmd: &Value) -> (&'static str, String) {
    let payload = cmd.get("payload").cloned().unwrap_or_else(|| json!({}));
    let cmd_id = clean_text(cmd.get("id"));
    let mut changed = false;
    let outcome = match clean_text(cmd.get("type")).as_str() {
        "product_edit" => all_or_nothing(conn, || { changed = apply_product_edit(conn, &payload)?; Ok(()) }),
        "stock_move" => all_or_nothing(conn, || { changed = apply_stock_move(conn, &cmd_id, &payload)?; Ok(()) }),
        "product_active" => all_or_nothing(conn, || { changed = apply_product_active(conn, &payload)?; Ok(()) }),
        "product_create" => all_or_nothing(conn, || { changed = apply_product_create(conn, &cmd_id, &payload)?; Ok(()) }),
        "catalog_save" => all_or_nothing(conn, || { changed = apply_catalog_save(conn, &cmd_id, &payload)?; Ok(()) }),
        "user_save" => all_or_nothing(conn, || { changed = apply_user_save(conn, &cmd_id, &payload)?; Ok(()) }),
        "role_permissions" => all_or_nothing(conn, || { changed = apply_role_permissions(conn, &payload)?; Ok(()) }),
        "sale_create" => all_or_nothing(conn, || { changed = apply_sale_create(conn, &cmd_id, &payload)?; Ok(()) }),
        other => Err(format!("Esta versión de la app no conoce la orden \"{}\"", other)),
    }.map(|_| changed);
    match outcome {
        Ok(changed) => {
            if changed {
                let seq = cloud_state(conn).get("remoteSeq").and_then(|v| v.as_i64()).unwrap_or(0);
                save_cloud_state(conn, &json!({"remoteSeq": seq + 1}));
            }
            ("aplicado", String::new())
        }
        Err(e) => ("rechazado", e),
    }
}

// La pantalla pregunta seguido; si el panel cambio algo le entregan los productos nuevos.
fn op_remote_sync(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    current_user(true, conn, sessions, token)?;
    let seq = cloud_state(conn).get("remoteSeq").and_then(|v| v.as_i64()).unwrap_or(0);
    let since = payload.get("since").and_then(|v| v.as_i64());
    if since == Some(seq) {
        return Ok(json!({"ok": true, "seq": seq}));
    }
    Ok(json!({
        "ok": true, "seq": seq, "products": list_items(conn, "products"),
        "categories": list_items(conn, "categories"), "units": list_items(conn, "units"),
        "suppliers": list_items(conn, "suppliers"), "presentations": list_items(conn, "presentations")
    }))
}

// Baja las ordenes pendientes, las aplica en orden y avisa el resultado. Si el aviso
// falla, la orden sigue pendiente y al repetirla se detecta que ya estaba aplicada.
fn pull_and_apply_commands(app: &tauri::AppHandle, token: &str) -> Result<(), String> {
    let cmds = rpc_call("pos_pull_commands", &json!({"p_token": token, "p_limit": 50}))?;
    for cmd in cmds.as_array().cloned().unwrap_or_default() {
        let (status, result) = with_db(app, |conn| apply_command(conn, &cmd)).ok_or("Error de base de datos local")?;
        rpc_call("pos_ack_command", &json!({"p_token": token, "p_command_id": clean_text(cmd.get("id")), "p_status": status, "p_result": result}))?;
    }
    Ok(())
}

fn cloud_step(app: &tauri::AppHandle, force_heartbeat: bool) -> Result<(), String> {
    let _one_at_a_time = CLOUD_STEP.lock().map_err(|_| "ocupado".to_string())?;
    let app_version = app.package_info().version.to_string();
    let (state, license_key, store_title) = with_db(app, |conn| {
        (cloud_state(conn), get_or_create_license_key(conn), assigned_store_title(conn))
    })
    .ok_or("Error de base de datos local")?;

    // 1. registro (una sola vez)
    let mut token = clean_text(state.get("token"));
    let mut status = clean_text(state.get("status"));
    if token.is_empty() {
        let r = rpc_call("pos_register_device", &json!({
            "p_license_key": license_key,
            "p_device_name": cloud_device_name(&store_title),
            "p_app_version": app_version,
            "p_business_name": if store_title.is_empty() { Value::Null } else { json!(store_title) }
        }));
        match r {
            Ok(v) => {
                token = clean_text(v.get("token"));
                status = clean_text(v.get("status"));
                with_db(app, |conn| save_cloud_state(conn, &json!({
                    "deviceId": clean_text(v.get("device_id")), "token": token, "status": status,
                    "registeredAt": now_iso(), "lastError": ""
                })));
            }
            Err(e) => {
                with_db(app, |conn| save_cloud_state(conn, &json!({"lastError": e})));
                return Err(e);
            }
        }
    }
    if status == "revocado" {
        return Ok(());
    }

    // 2. latido
    let last_hb = state.get("lastHeartbeatMs").and_then(|v| v.as_i64()).unwrap_or(0);
    if force_heartbeat || now_millis() - last_hb >= HEARTBEAT_SECS * 1000 || status != "aprobado" {
        let cash = with_db(app, |conn| get_item(conn, "cash_state", "current")).flatten().unwrap_or_else(|| json!({}));
        let r = rpc_call("pos_heartbeat", &json!({
            "p_token": token,
            "p_info": {
                "app_version": app_version,
                "device_name": cloud_device_name(&store_title),
                "business_name": if store_title.is_empty() { Value::Null } else { json!(store_title) },
                "session_user": active_session_user(app),
                "cash_open": truthy_opt(cash.get("isOpen")),
                "cash_period_start": opt_text(cash.get("periodStart")),
                "cash_opening_amount": num_of(cash.get("openingAmount"))
            }
        }));
        match r {
            Ok(v) => {
                status = clean_text(v.get("status"));
                with_db(app, |conn| save_cloud_state(conn, &json!({
                    "status": status, "lastHeartbeatMs": now_millis(), "lastError": ""
                })));
            }
            Err(e) => {
                if e.contains("no registrada o revocada") {
                    status = "revocado".to_string();
                }
                with_db(app, |conn| save_cloud_state(conn, &json!({"status": status, "lastError": e})));
                return Err(e);
            }
        }
    }
    if status != "aprobado" {
        return Ok(());
    }

    // 2b. licencia firmada (cada 10 minutos o al forzar). Si falla no se detiene el envio.
    let last_lic = state.get("lastLicenseMs").and_then(|v| v.as_i64()).unwrap_or(0);
    if force_heartbeat || now_millis() - last_lic >= LICENSE_REFRESH_SECS * 1000 {
        if let Ok((payload, signature)) = fetch_signed_license(&token) {
            with_db(app, |conn| {
                if store_signed_license(conn, &payload, &signature).is_ok() {
                    save_cloud_state(conn, &json!({"lastLicenseMs": now_millis()}));
                }
            });
        }
    }

    // 3. carga inicial (una vez, al quedar aprobada): encola todo lo local
    if !truthy_opt(state.get("initialLoadDone")) {
        with_db(app, |conn| {
            if outbox_enqueue_all(conn).is_ok() {
                save_cloud_state(conn, &json!({"initialLoadDone": true, "initialLoadAt": now_iso()}));
            }
        });
    }

    // 3a. cajas que ya tenian la carga inicial: los catalogos suben una vez (v0.2.16)
    if !truthy_opt(state.get("catalogsLoadDone")) {
        with_db(app, |conn| {
            if outbox_enqueue_catalogs(conn).is_ok() {
                save_cloud_state(conn, &json!({"catalogsLoadDone": true}));
            }
        });
    }

    // 3a'. usuarios sin identificador interno (antes de la v0.2.17): se les asigna una vez
    if !truthy_opt(state.get("usersUidDone")) {
        with_db(app, |conn| {
            if assign_user_uids(conn).is_ok() {
                save_cloud_state(conn, &json!({"usersUidDone": true}));
            }
        });
    }

    // 3b. ordenes del panel (antes de enviar, para que el cambio suba en este mismo ciclo).
    // Con el servicio suspendido se quedan esperando, igual que un cambio hecho en la caja.
    if with_db(app, |conn| ensure_not_blocked(conn).is_ok()).unwrap_or(false) {
        if let Err(e) = pull_and_apply_commands(app, &token) {
            with_db(app, |conn| save_cloud_state(conn, &json!({"lastError": e})));
        }
    }

    // 4. vaciar la cola por lotes
    for _ in 0..200 {
        let (batch, keys) = with_db(app, |conn| build_push_batch(conn, PUSH_BATCH)).ok_or("Error de base de datos local")?;
        if keys.is_empty() {
            break;
        }
        match rpc_call("pos_push", &json!({"p_token": token, "p_batch": batch})) {
            Ok(_) => {
                with_db(app, |conn| {
                    ack_push_batch(conn, &keys);
                    save_cloud_state(conn, &json!({"lastPushOkAt": now_iso(), "lastError": ""}));
                });
            }
            Err(e) => {
                with_db(app, |conn| save_cloud_state(conn, &json!({"lastError": e})));
                return Err(e);
            }
        }
    }
    Ok(())
}

// Hilo en segundo plano: envia en cuanto hay cambios y manda el latido cada minuto.
// Si falla, reintenta cada vez mas espaciado (5 s, 15 s, 1 min, hasta 5 min).
fn cloud_worker(app: tauri::AppHandle) {
    std::thread::sleep(Duration::from_secs(8));
    let backoff = [5u64, 15, 60, 300];
    let mut fails = 0usize;
    let mut force = true;
    loop {
        match cloud_step(&app, force) {
            Ok(()) => fails = 0,
            Err(_) => fails = (fails + 1).min(backoff.len()),
        }
        let wait = if fails == 0 { HEARTBEAT_SECS as u64 } else { backoff[fails - 1] };
        force = wait_cloud_worker(Duration::from_secs(wait));
        // pequena pausa para juntar en un solo envio los cambios de una misma venta
        std::thread::sleep(Duration::from_millis(1500));
    }
}

// ---------- preticket: el ticket en curso, para verlo desde el panel web ----------
//
// Solo lectura para el panel. La pantalla manda una copia del ticket que se está armando
// cada vez que cambia y este hilo la sube con la RPC pos_preticket_push. NO usa la base
// local ni la cola (outbox): no toca ventas, productos, existencias ni movimientos. Se
// guarda solo la última copia; si no hay internet se reemplaza por la siguiente.

const PRETICKET_MAX_LINES: usize = 200;
const PRETICKET_MAX_BYTES: usize = 256 * 1024;

struct PreticketState {
    latest: Value,
    version: u64,
    sent: u64,
}

static PRETICKET: OnceLock<(Mutex<PreticketState>, Condvar)> = OnceLock::new();

fn preticket_cell() -> &'static (Mutex<PreticketState>, Condvar) {
    PRETICKET.get_or_init(|| (Mutex::new(PreticketState { latest: Value::Null, version: 0, sent: 0 }), Condvar::new()))
}

fn short_text(v: Option<&Value>, max: usize) -> String {
    clean_text(v).chars().take(max).collect()
}

// Solo pasan los campos que el panel muestra (sin costo). El total se calcula aquí.
fn preticket_clean(t: &Value) -> Value {
    let items: Vec<Value> = t
        .get("items")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter(|l| l.is_object())
                .take(PRETICKET_MAX_LINES)
                .map(|l| {
                    json!({
                        "sku": short_text(l.get("sku"), 80),
                        "barcode": short_text(l.get("barcode"), 40),
                        "name": short_text(l.get("name"), 120),
                        "presentation": short_text(l.get("presentation"), 60),
                        "qty": num_of(l.get("qty")).max(0.0),
                        "price": num_of(l.get("price")).max(0.0)
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let total: f64 = items.iter().map(|l| num_of(l.get("qty")) * num_of(l.get("price"))).sum();
    let held = t.get("heldCount").and_then(|v| v.as_u64()).unwrap_or(0).min(99);
    json!({
        "items": items,
        "total": (total * 100.0).round() / 100.0,
        "cashier": short_text(t.get("cashier"), 80),
        "heldCount": held,
        "at": now_iso()
    })
}

// Guarda la copia más nueva y despierta al hilo. Devuelve su número de versión.
fn preticket_store(t: Value) -> u64 {
    let (m, c) = preticket_cell();
    let v = match m.lock() {
        Ok(mut s) => {
            s.latest = t;
            s.version += 1;
            s.version
        }
        Err(_) => 0,
    };
    c.notify_all();
    v
}

// Espera hasta `timeout` a que haya una copia sin enviar y la devuelve con su versión.
fn preticket_pending(timeout: Duration) -> Option<(Value, u64)> {
    let (m, c) = preticket_cell();
    let guard = m.lock().ok()?;
    let (guard, _) = c.wait_timeout_while(guard, timeout, |s| s.version == s.sent).ok()?;
    if guard.version == guard.sent {
        return None;
    }
    Some((guard.latest.clone(), guard.version))
}

fn preticket_mark_sent(version: u64) {
    let (m, _) = preticket_cell();
    if let Ok(mut s) = m.lock() {
        if s.sent < version {
            s.sent = version;
        }
    }
}

#[tauri::command]
fn preticket_set(ticket: Value) -> Value {
    let size = serde_json::to_string(&ticket).map(|s| s.len()).unwrap_or(usize::MAX);
    if !ticket.is_object() || size > PRETICKET_MAX_BYTES {
        return json!({"ok": false, "error": "Ticket no valido"});
    }
    preticket_store(preticket_clean(&ticket));
    json!({"ok": true})
}

// Hilo aparte del de envío: nunca espera a la cola ni la retrasa.
fn preticket_worker(app: tauri::AppHandle) {
    std::thread::sleep(Duration::from_secs(10));
    let backoff = [5u64, 15, 30, 60];
    let mut fails = 0usize;
    loop {
        if preticket_pending(Duration::from_secs(3600)).is_none() {
            continue;
        }
        // juntar en un solo envío los cambios seguidos (escanear varias piezas)
        std::thread::sleep(Duration::from_millis(700));
        let Some((ticket, version)) = preticket_pending(Duration::ZERO) else { continue };
        let (token, status) = with_db(&app, |conn| {
            let st = cloud_state(conn);
            (clean_text(st.get("token")), clean_text(st.get("status")))
        })
        .unwrap_or_default();
        let sent = if token.is_empty() || status != "aprobado" {
            Err("Caja sin aprobar".to_string())
        } else {
            rpc_call("pos_preticket_push", &json!({"p_token": token, "p_ticket": ticket}))
        };
        match sent {
            Ok(_) => {
                fails = 0;
                preticket_mark_sent(version);
            }
            Err(_) => {
                fails = (fails + 1).min(backoff.len());
                std::thread::sleep(Duration::from_secs(backoff[fails - 1]));
            }
        }
    }
}

fn cloud_status(conn: &Connection) -> Value {
    let st = cloud_state(conn);
    let status = clean_text(st.get("status"));
    let pending = outbox_count(conn);
    let last_error = clean_text(st.get("lastError"));
    let message = match status.as_str() {
        "aprobado" if pending == 0 => "Al dia".to_string(),
        "aprobado" if last_error.is_empty() => format!("Enviando {} cambio(s)", pending),
        "aprobado" => format!("Sin conexion: {} cambio(s) guardados para enviar", pending),
        "pendiente" => format!("Caja pendiente de aprobacion ({} cambio(s) guardados para enviar)", pending),
        "revocado" => "Esta caja fue dada de baja en la nube".to_string(),
        _ => format!("Aun sin conectar a la nube ({} cambio(s) guardados para enviar)", pending),
    };
    json!({
        "ok": status == "aprobado" && last_error.is_empty(),
        "status": if status.is_empty() { "sin_registrar".to_string() } else { status },
        "pending": pending,
        "lastPushOkAt": clean_text(st.get("lastPushOkAt")),
        "error": last_error,
        "message": message
    })
}

// Lo llama la pantalla (boton Actualizar y cada 20 min). No usa la red: despierta al
// hilo de envio y responde al instante con el estado actual.
#[tauri::command]
fn sync_to_cloud(db: tauri::State<DbConn>) -> Value {
    wake_cloud_worker(true);
    match db.0.lock() {
        Ok(conn) => cloud_status(&conn),
        Err(_) => json!({"ok": false, "error": "Error de base de datos local"}),
    }
}

// ---------- caja en el celular por Wi-Fi (prueba) ----------
// Con el interruptor encendido (solo administrador), la app abre un servidor dentro de la
// red de la tienda. El celular abre http://IP-DE-LA-PC:8787, se enlaza una vez con el
// codigo de 6 digitos que muestra la PC y entra con su PIN. Usa la MISMA base y las
// mismas reglas (dispatch): no hay otra copia de productos ni de existencias. Desde el
// celular solo se vende y se consulta; lo demas se hace en la PC. La nube sigue
// recibiendo todo desde la PC, igual que siempre.
const LAN_PORT: u16 = 8787;
const LAN_INDEX: &str = include_str!("../../src/index.html");
const LAN_LUCIDE: &str = include_str!("../../src/vendor/lucide-1.62.0.min.js");
const LAN_ALLOWED_OPS: [&str; 8] = ["bootstrap", "login", "logout", "data", "checkout", "remote_sync", "license_status", "history"];
const LAN_MAX_BODY: usize = 2 * 1024 * 1024;

struct LanGuard { fails: u32, locked_until: i64 }
static LAN_GUARD: Mutex<LanGuard> = Mutex::new(LanGuard { fails: 0, locked_until: 0 });
static LAN_ERROR: Mutex<String> = Mutex::new(String::new());
static LAN_LISTENING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(text.as_bytes());
    h.finalize().iter().map(|b| format!("{:02x}", b)).collect()
}

// Azar para el codigo y el enlace: RandomState trae llaves del sistema operativo.
fn strong_random_hex() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut seed = random_text();
    for _ in 0..4 {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write(seed.as_bytes());
        seed.push_str(&format!("{:x}", h.finish()));
    }
    sha256_hex(&seed)
}

fn lan_new_code() -> String {
    let hex = strong_random_hex();
    let n = u64::from_str_radix(&hex[..15], 16).unwrap_or(0) % 1_000_000;
    format!("{:06}", n)
}

fn lan_cfg(conn: &Connection) -> Value {
    get_item(conn, "lan", "config").unwrap_or_else(|| json!({}))
}

fn lan_enabled(conn: &Connection) -> bool {
    truthy_opt(lan_cfg(conn).get("enabled"))
}

fn lan_device_count(conn: &Connection) -> usize {
    lan_cfg(conn).get("devices").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0)
}

// Direccion de esta PC en la red (no manda nada: solo pregunta la ruta).
fn lan_local_ip() -> Option<String> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("192.168.255.255:9").or_else(|_| sock.connect("8.8.8.8:80")).ok()?;
    let ip = sock.local_addr().ok()?.ip();
    if ip.is_unspecified() || ip.is_loopback() { None } else { Some(ip.to_string()) }
}

fn lan_status_value(conn: &Connection) -> Value {
    let cfg = lan_cfg(conn);
    let enabled = truthy_opt(cfg.get("enabled"));
    let ip = lan_local_ip();
    let url = ip.as_ref().map(|i| format!("http://{}:{}", i, LAN_PORT)).unwrap_or_default();
    json!({
        "ok": true, "enabled": enabled, "port": LAN_PORT, "url": url,
        "code": if enabled { cfg.get("code").cloned().unwrap_or(json!("")) } else { json!("") },
        "devices": lan_device_count(conn),
        "listening": LAN_LISTENING.load(Ordering::SeqCst),
        "error": LAN_ERROR.lock().map(|e| e.clone()).unwrap_or_default()
    })
}

fn op_lan_status(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    assert_role(&user, &["admin"])?;
    Ok(lan_status_value(conn))
}

// enabled: prende o apaga. newCode: codigo nuevo y se desenlazan los celulares.
fn op_lan_set(conn: &Connection, sessions: &mut HashMap<String, Session>, token: &str, payload: &Value) -> Result<Value, String> {
    let user = current_user(true, conn, sessions, token)?.unwrap();
    assert_role(&user, &["admin"])?;
    let mut cfg = lan_cfg(conn);
    if !cfg.is_object() { cfg = json!({}); }
    if let Some(e) = payload.get("enabled").and_then(|v| v.as_bool()) {
        cfg["enabled"] = json!(e);
    }
    let missing_code = clean_text(cfg.get("code")).is_empty();
    if truthy_opt(payload.get("newCode")) || missing_code {
        cfg["code"] = json!(lan_new_code());
        cfg["devices"] = json!([]);
    }
    cfg["changedBy"] = json!(display_or_username(&user));
    cfg["changedAt"] = json!(now_iso());
    create_item(conn, "lan", "config", &cfg)?;
    if let Ok(mut g) = LAN_GUARD.lock() { g.fails = 0; g.locked_until = 0; }
    Ok(lan_status_value(conn))
}

// Enlace con el codigo. 5 intentos malos bloquean 5 minutos.
fn lan_pair(conn: &Connection, body: &Value) -> (u16, Value) {
    let now = now_millis();
    if let Ok(g) = LAN_GUARD.lock() {
        if g.locked_until > now {
            return (429, json!({"ok": false, "error": "Demasiados intentos. Espera 5 minutos."}));
        }
    }
    let cfg = lan_cfg(conn);
    if !truthy_opt(cfg.get("enabled")) {
        return (403, json!({"ok": false, "error": "La caja en el celular está apagada en la PC."}));
    }
    let code: String = clean_text(body.get("code")).chars().filter(|c| c.is_ascii_digit()).collect();
    let expected = clean_text(cfg.get("code"));
    if expected.is_empty() || code != expected {
        if let Ok(mut g) = LAN_GUARD.lock() {
            g.fails += 1;
            if g.fails >= 5 { g.fails = 0; g.locked_until = now + 5 * 60 * 1000; }
        }
        return (401, json!({"ok": false, "error": "Código incorrecto"}));
    }
    if let Ok(mut g) = LAN_GUARD.lock() { g.fails = 0; }
    let token = strong_random_hex();
    let name: String = clean_text(body.get("name")).chars().take(40).collect();
    let mut cfg = cfg;
    let mut devices = cfg.get("devices").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    devices.push(json!({"hash": sha256_hex(&token), "name": if name.is_empty() { "Celular".to_string() } else { name }, "pairedAt": now_iso()}));
    if devices.len() > 10 { let cut = devices.len() - 10; devices.drain(0..cut); }
    cfg["devices"] = json!(devices);
    if create_item(conn, "lan", "config", &cfg).is_err() {
        return (500, json!({"ok": false, "error": "No se pudo guardar el enlace"}));
    }
    (200, json!({"ok": true, "token": token}))
}

fn lan_device_ok(conn: &Connection, token: &str) -> bool {
    if token.len() < 32 { return false; }
    let cfg = lan_cfg(conn);
    if !truthy_opt(cfg.get("enabled")) { return false; }
    let h = sha256_hex(token);
    cfg.get("devices").and_then(|v| v.as_array())
        .map(|a| a.iter().any(|d| clean_text(d.get("hash")) == h)).unwrap_or(false)
}

// Lo que pide el celular, ya enlazado. Solo vender y consultar.
fn lan_call(conn: &Connection, sessions: &mut HashMap<String, Session>, body: &Value) -> Value {
    let op = clean_text(body.get("op"));
    if !LAN_ALLOWED_OPS.contains(&op.as_str()) {
        return json!({"ok": false, "error": "Desde el celular solo se vende y se consulta. Esto se hace en la PC."});
    }
    let token = clean_text(body.get("sessionToken"));
    let mut payload = body.get("payload").cloned().unwrap_or_else(|| json!({}));
    if !payload.is_object() { payload = json!({}); }
    if op == "checkout" { payload["terminal"] = json!("Celular"); }
    match dispatch(&op, &payload, &token, conn, sessions) {
        Ok(v) => v,
        Err(msg) => json!({"ok": false, "error": msg}),
    }
}

struct HttpReq { method: String, path: String, headers: HashMap<String, String>, body: Vec<u8> }

fn read_http_request(stream: &mut std::net::TcpStream) -> Option<HttpReq> {
    use std::io::Read;
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let (header_end, content_len) = loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 { return None; }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]).to_string();
            let cl = head.lines().find_map(|l| {
                let low = l.to_ascii_lowercase();
                low.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))
            }).unwrap_or(0);
            break (pos + 4, cl);
        }
        if buf.len() > 64 * 1024 { return None; }
    };
    if content_len > LAN_MAX_BODY { return None; }
    while buf.len() < header_end + content_len {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 { return None; }
        buf.extend_from_slice(&chunk[..n]);
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let first = lines.next()?.to_string();
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.split('?').next().unwrap_or("/").to_string();
    let mut headers = HashMap::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') { headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string()); }
    }
    let body = buf[header_end..header_end + content_len].to_vec();
    Some(HttpReq { method, path, headers, body })
}

fn http_reply(stream: &mut std::net::TcpStream, status: u16, ctype: &str, body: &[u8]) {
    use std::io::Write;
    let reason = match status { 200 => "OK", 401 => "Unauthorized", 403 => "Forbidden", 404 => "Not Found", 405 => "Method Not Allowed", 429 => "Too Many Requests", _ => "Error" };
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        status, reason, ctype, body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

// Atiende una peticion. db y sessions son las mismas de la app (se pasan como cierres
// para poder probarlo sin Tauri).
fn lan_route(req: &HttpReq, with_conn: &dyn Fn(&mut dyn FnMut(&Connection, &mut HashMap<String, Session>) -> (u16, Value)) -> Option<(u16, Value)>) -> (u16, &'static str, Vec<u8>) {
    let json_out = |r: Option<(u16, Value)>| -> (u16, &'static str, Vec<u8>) {
        let (s, v) = r.unwrap_or((500, json!({"ok": false, "error": "Error de base de datos local"})));
        (s, "application/json; charset=utf-8", v.to_string().into_bytes())
    };
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => (200, "text/html; charset=utf-8", LAN_INDEX.as_bytes().to_vec()),
        ("GET", "/vendor/lucide-1.62.0.min.js") => (200, "application/javascript; charset=utf-8", LAN_LUCIDE.as_bytes().to_vec()),
        ("POST", "/api/pair") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
            json_out(with_conn(&mut |conn, _s| lan_pair(conn, &body)))
        }
        ("POST", "/api/call") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
            let dev = req.headers.get("x-tp-lan").cloned().unwrap_or_default();
            json_out(with_conn(&mut |conn, sessions| {
                if !lan_device_ok(conn, &dev) {
                    return (401, json!({"ok": false, "error": "PAIR"}));
                }
                (200, lan_call(conn, sessions, &body))
            }))
        }
        ("GET", _) => (404, "text/plain; charset=utf-8", b"No encontrado".to_vec()),
        _ => (405, "text/plain; charset=utf-8", b"Metodo no permitido".to_vec()),
    }
}

fn lan_handle(app: &tauri::AppHandle, mut stream: std::net::TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));
    let req = match read_http_request(&mut stream) { Some(r) => r, None => return };
    let with_conn = |f: &mut dyn FnMut(&Connection, &mut HashMap<String, Session>) -> (u16, Value)| -> Option<(u16, Value)> {
        let db = app.state::<DbConn>();
        let sessions = app.state::<SessionStore>();
        let conn = db.0.lock().ok()?;
        let mut sess = sessions.0.lock().ok()?;
        Some(f(&conn, &mut sess))
    };
    let (status, ctype, body) = lan_route(&req, &with_conn);
    http_reply(&mut stream, status, ctype, &body);
}

fn lan_set_error(msg: &str) {
    if let Ok(mut e) = LAN_ERROR.lock() { *e = msg.to_string(); }
}

// Hilo de fondo: abre el servidor cuando el interruptor esta encendido y lo cierra
// cuando se apaga. Nunca toca la venta de la PC.
fn lan_worker(app: tauri::AppHandle) {
    loop {
        if !with_db(&app, lan_enabled).unwrap_or(false) {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }
        let listener = match std::net::TcpListener::bind(("0.0.0.0", LAN_PORT)) {
            Ok(l) => l,
            Err(e) => {
                lan_set_error(&format!("No se pudo abrir el puerto {}: {}", LAN_PORT, e));
                std::thread::sleep(Duration::from_secs(5));
                continue;
            }
        };
        if listener.set_nonblocking(true).is_err() { std::thread::sleep(Duration::from_secs(5)); continue; }
        lan_set_error("");
        LAN_LISTENING.store(true, Ordering::SeqCst);
        let mut last_check = now_millis();
        loop {
            match listener.accept() {
                Ok((stream, _addr)) => {
                    let _ = stream.set_nonblocking(false);
                    let app2 = app.clone();
                    std::thread::spawn(move || lan_handle(&app2, stream));
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(120)),
                Err(_) => std::thread::sleep(Duration::from_millis(500)),
            }
            if now_millis() - last_check > 2000 {
                last_check = now_millis();
                if !with_db(&app, lan_enabled).unwrap_or(false) { break; }
            }
        }
        LAN_LISTENING.store(false, Ordering::SeqCst);
    }
}

fn main() {
    tauri::Builder::default()
        .setup(|app| {
            let handle = app.handle();
            let data_dir = handle
                .path_resolver()
                .app_data_dir()
                .expect("no se pudo resolver el directorio de datos de la app");
            fs::create_dir_all(&data_dir).ok();
            let db_path = data_dir.join("tienda_pos.sqlite");
            let conn = Connection::open(db_path).expect("no se pudo abrir la base de datos");
            init_db(&conn);
            app.manage(DbConn(Mutex::new(conn)));
            app.manage(SessionStore(Mutex::new(HashMap::new())));
            // envio a la nube en segundo plano (nunca bloquea la venta)
            let cloud_handle = handle.clone();
            std::thread::spawn(move || cloud_worker(cloud_handle));
            // preticket para el panel (solo una copia del ticket en curso; no toca la base)
            let preticket_handle = handle.clone();
            std::thread::spawn(move || preticket_worker(preticket_handle));
            // caja en el celular por Wi-Fi: solo escucha si el administrador la prende
            let lan_handle_app = handle.clone();
            std::thread::spawn(move || lan_worker(lan_handle_app));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![backend_call, check_license, check_for_update, download_and_launch_update, sync_to_cloud, exit_app, preticket_set])
        .run(tauri::generate_context!())
        .expect("error al ejecutar la aplicacion Tauri");
}

// ---------- pruebas automaticas (no se incluyen en el programa final) ----------
// Se ejecutan con `cargo test` antes de publicar cada version. El flujo de GitHub
// Actions las corre y NO publica nada si alguna falla.
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn fresh() -> (Connection, HashMap<String, Session>, String) {
        let conn = Connection::open_in_memory().unwrap();
        init_db(&conn);
        let mut sessions = HashMap::new();
        dispatch("setup_admin", &json!({"loginCode":"1234","password":"1234","displayName":"Admin"}), "", &conn, &mut sessions).unwrap();
        let r = dispatch("login", &json!({"code":"1234"}), "", &conn, &mut sessions).unwrap();
        let token = r["sessionToken"].as_str().unwrap().to_string();
        (conn, sessions, token)
    }
    fn put(conn: &Connection, sku: &str, barcode: &str, name: &str, price: f64, stock: f64) {
        create_item(conn, "products", sku, &json!({"sku":sku,"barcode":barcode,"name":name,"category":"Bebidas","presentation":"Pieza","unit":"pieza","stock":stock,"minStock":1,"price":price,"cost":price/2.0,"active":true})).unwrap();
    }
    fn count(conn: &Connection) -> usize { list_items(conn, "products").len() }
    fn stock_of(conn: &Connection, sku: &str) -> f64 { num_of(get_item(conn, "products", sku).unwrap().get("stock")) }



    // ---------- v0.2.23: lotes y caducidad (modulo farmacia) ----------
    fn lot_qty(conn: &Connection, sku: &str, lot: &str) -> f64 {
        lots_all_of(conn, sku).iter().filter(|l| clean_text(l.get("lot")) == lot).map(|l| num_of(l.get("qty"))).sum()
    }
    // La regla de siempre: lotes <= existencia, y existencia = suma de movimientos.
    fn lots_invariant(conn: &Connection, sku: &str) {
        let stock = stock_of(conn, sku);
        let total = lots_total(&lots_of(conn, sku));
        assert!(total <= stock + 1e-9, "los lotes ({}) no pueden pasar la existencia ({})", total, stock);
        assert!(lots_all_of(conn, sku).iter().all(|l| num_of(l.get("qty")) >= -1e-9), "ningún lote en negativo");
    }
    fn day(offset: i64) -> String { (chrono::Local::now().date_naive() + chrono::Duration::days(offset)).format("%Y-%m-%d").to_string() }
    fn farmacia() -> (Connection, HashMap<String, Session>, String) {
        let (conn, mut s, t) = fresh();
        dispatch("pharmacy_set", &json!({"enabled": true}), &t, &conn, &mut s).unwrap();
        dispatch("open_cash_register", &json!({"openingAmount": 100}), &t, &conn, &mut s).unwrap();
        (conn, s, t)
    }

    // v0.2.27: "¿Lleva caducidad?" se guarda en el producto; si lleva, la entrada exige lote y caducidad
    #[test]
    fn lleva_caducidad_exige_lote_y_caducidad() {
        let (conn, mut s, t) = farmacia();
        put(&conn, "MED-1", "750", "Ibuprofeno 400", 40.0, 2.0);
        let before = get_item(&conn, "products", "MED-1").unwrap();
        // primera entrada: contesta "Sí" pero sin lote -> no se guarda nada
        let e = dispatch("movement", &json!({"type":"entrada_compra","sku":"MED-1","quantity":5,"expiryMode":"si","expiry":day(90),"reason":"Compra"}), &t, &conn, &mut s).unwrap_err();
        assert!(e.starts_with("LOTE_REQUERIDO:"), "{}", e);
        assert_eq!(stock_of(&conn, "MED-1"), 2.0);
        assert_eq!(clean_text(get_item(&conn, "products", "MED-1").unwrap().get("expiryMode")), "", "si falla, tampoco se guarda la respuesta");
        // con lote S/L y fecha entra y la respuesta queda en el producto
        dispatch("movement", &json!({"type":"entrada_compra","sku":"MED-1","quantity":5,"expiryMode":"Sí","lot":"s/l","expiry":day(90),"reason":"Compra"}), &t, &conn, &mut s).unwrap();
        let p = get_item(&conn, "products", "MED-1").unwrap();
        assert_eq!(clean_text(p.get("expiryMode")), "si");
        assert_eq!(stock_of(&conn, "MED-1"), 7.0);
        assert_eq!(lot_qty(&conn, "MED-1", "S/L"), 5.0);
        for k in ["name", "barcode", "price", "cost", "category"] { assert_eq!(p.get(k), before.get(k), "{} intacto", k); }
        // siguientes entradas: ya no se contesta, pero sigue pidiendo lote
        let e = dispatch("movement", &json!({"type":"entrada_compra","sku":"MED-1","quantity":1,"lot":"A1","reason":"Compra"}), &t, &conn, &mut s).unwrap_err();
        assert!(e.starts_with("LOTE_REQUERIDO:"), "{}", e);
        // la respuesta no se puede cambiar desde una entrada
        dispatch("movement", &json!({"type":"entrada_compra","sku":"MED-1","quantity":1,"expiryMode":"no","lot":"A1","expiry":day(30),"reason":"Compra"}), &t, &conn, &mut s).unwrap();
        assert_eq!(clean_text(get_item(&conn, "products", "MED-1").unwrap().get("expiryMode")), "si");
        // salidas y mermas no piden lote
        dispatch("movement", &json!({"type":"merma","sku":"MED-1","quantity":1,"reason":"Roto"}), &t, &conn, &mut s).unwrap();
        lots_invariant(&conn, "MED-1");
        // "No": entra sin lote, como siempre
        put(&conn, "GAS-1", "751", "Gasas", 10.0, 0.0);
        dispatch("movement", &json!({"type":"entrada_compra","sku":"GAS-1","quantity":4,"expiryMode":"no","reason":"Compra"}), &t, &conn, &mut s).unwrap();
        assert_eq!(clean_text(get_item(&conn, "products", "GAS-1").unwrap().get("expiryMode")), "no");
        assert!(lots_all_of(&conn, "GAS-1").is_empty());
        // un producto sin contestar (como los de antes) entra igual que siempre
        put(&conn, "OLD-1", "752", "Algodón", 12.0, 1.0);
        dispatch("movement", &json!({"type":"entrada_compra","sku":"OLD-1","quantity":2,"reason":"Compra"}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "OLD-1"), 3.0);
    }

    #[test]
    fn alta_con_caducidad_e_ingrediente() {
        let (conn, mut s, t) = farmacia();
        let rec = |extra: Value| { let mut r = json!({"barcode":"7501","name":"Paracetamol 500","category":"General","price":30,"cost":12,"stock":10,"minStock":2,"expiryMode":"si","ingredient":"Paracetamol"}); for (k, v) in extra.as_object().unwrap() { r[k] = v.clone(); } r };
        let e = dispatch("save_product", &json!({"record": rec(json!({})), "mode":"new"}), &t, &conn, &mut s).unwrap_err();
        assert!(e.starts_with("LOTE_REQUERIDO:"), "{}", e);
        assert!(list_items(&conn, "products").is_empty(), "si falta el lote no se da de alta nada");
        let r = dispatch("save_product", &json!({"record": rec(json!({"lot":"L77","expiry":day(300)})), "mode":"new"}), &t, &conn, &mut s).unwrap();
        let sku = clean_text(r["product"].get("sku"));
        let p = get_item(&conn, "products", &sku).unwrap();
        assert_eq!(clean_text(p.get("ingredient")), "Paracetamol");
        assert_eq!(clean_text(p.get("expiryMode")), "si");
        assert_eq!(stock_of(&conn, &sku), 10.0);
        assert_eq!(lot_qty(&conn, &sku, "L77"), 10.0);
        lots_invariant(&conn, &sku);
        // en 0 solo se guarda la respuesta (el lote se pide en la primera entrada)
        dispatch("save_product", &json!({"record": rec(json!({"barcode":"7502","name":"Naproxeno","stock":0})), "mode":"new"}), &t, &conn, &mut s).unwrap();
        // editar sin mandar los campos nuevos los conserva; mandarlos los cambia y queda anotado
        dispatch("save_product", &json!({"record": {"barcode":"7501","name":"Paracetamol 500","category":"General","price":31,"cost":12,"minStock":2}, "editingSku": sku, "mode":"edit"}), &t, &conn, &mut s).unwrap();
        let p = get_item(&conn, "products", &sku).unwrap();
        assert_eq!(clean_text(p.get("ingredient")), "Paracetamol");
        assert_eq!(clean_text(p.get("expiryMode")), "si");
        assert_eq!(stock_of(&conn, &sku), 10.0, "editar nunca cambia la existencia");
        dispatch("save_product", &json!({"record": {"barcode":"7501","name":"Paracetamol 500","category":"General","price":31,"cost":12,"minStock":2,"ingredient":"Acetaminofén","expiryMode":""}, "editingSku": sku, "mode":"edit"}), &t, &conn, &mut s).unwrap();
        assert_eq!(clean_text(get_item(&conn, "products", &sku).unwrap().get("ingredient")), "Acetaminofén");
        let ed = list_items(&conn, "moves").into_iter().filter(|m| clean_text(m.get("type")) == "edicion_producto").last().unwrap();
        assert!(clean_text(ed.get("notes")).contains("Ingrediente activo"), "{}", clean_text(ed.get("notes")));
        // sin el modo farmacia, "lleva caducidad" no pide lote
        let (conn2, mut s2, t2) = fresh();
        dispatch("save_product", &json!({"record": rec(json!({})), "mode":"new"}), &t2, &conn2, &mut s2).unwrap();
        assert_eq!(list_items(&conn2, "products").len(), 1);
    }

    #[test]
    fn lotes_sin_modulo_todo_queda_igual() {
        let (conn, mut s, t) = fresh();
        put(&conn, "MED-1", "750", "Paracetamol 500", 30.0, 10.0);
        dispatch("open_cash_register", &json!({"openingAmount": 100}), &t, &conn, &mut s).unwrap();
        // sin el modulo, el lote que llegue se ignora: no se crea ningun lote
        dispatch("movement", &json!({"type":"entrada_compra","sku":"MED-1","quantity":5,"lot":"A1","expiry":day(90),"reason":"Compra"}), &t, &conn, &mut s).unwrap();
        assert!(lots_all_of(&conn, "MED-1").is_empty());
        dispatch("checkout", &json!({"clientId":"V1","items":[{"sku":"MED-1","qty":3}],"payments":{"Efectivo":90.0}}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "MED-1"), 12.0);
        let ventas: Vec<Value> = list_items(&conn, "moves").into_iter().filter(|m| clean_text(m.get("type")) == "venta").collect();
        assert!(ventas[0].get("lots").is_none(), "una tienda sin lotes no guarda nada nuevo en sus movimientos");
        let st = dispatch("data", &json!({}), &t, &conn, &mut s).unwrap();
        assert_eq!(st["pharmacy"], false);
    }

    #[test]
    fn lotes_entrada_y_venta_fefo() {
        let (conn, mut s, t) = farmacia();
        put(&conn, "MED-1", "750", "Amoxicilina 500", 80.0, 4.0); // 4 piezas de antes: "Sin lote"
        dispatch("movement", &json!({"type":"entrada_compra","sku":"MED-1","quantity":5,"lot":"b2","expiry":day(200),"reason":"Compra"}), &t, &conn, &mut s).unwrap();
        dispatch("movement", &json!({"type":"entrada_compra","sku":"MED-1","quantity":3,"lot":"A1","expiry":day(40),"reason":"Compra"}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "MED-1"), 12.0);
        assert_eq!(lot_qty(&conn, "MED-1", "B2"), 5.0, "el lote se guarda en mayusculas");
        // venta de 6: 4 de "Sin lote" y 2 del que caduca antes (A1)
        dispatch("checkout", &json!({"clientId":"V1","items":[{"sku":"MED-1","qty":6}],"payments":{"Efectivo":480.0}}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "MED-1"), 6.0);
        assert_eq!(lot_qty(&conn, "MED-1", "A1"), 1.0);
        assert_eq!(lot_qty(&conn, "MED-1", "B2"), 5.0);
        let v = list_items(&conn, "moves").into_iter().find(|m| clean_text(m.get("type")) == "venta").unwrap();
        let lots = v["lots"].as_array().unwrap();
        assert_eq!(lots.len(), 2);
        assert_eq!(lots[0]["lot"], "");
        assert_eq!(lots[0]["qty"].as_f64().unwrap(), 4.0);
        assert_eq!(lots[1]["lot"], "A1");
        lots_invariant(&conn, "MED-1");
        // misma entrada (mismo lote y fecha) se suma al lote que ya existe
        dispatch("movement", &json!({"type":"entrada_compra","sku":"MED-1","quantity":2,"lot":"A1","expiry":day(40),"reason":"Compra"}), &t, &conn, &mut s).unwrap();
        assert_eq!(lots_all_of(&conn, "MED-1").iter().filter(|l| clean_text(l.get("lot")) == "A1").count(), 1);
        assert_eq!(lot_qty(&conn, "MED-1", "A1"), 3.0);
        lots_invariant(&conn, "MED-1");
    }

    #[test]
    fn lotes_no_se_vende_lo_caducado() {
        let (conn, mut s, t) = farmacia();
        put(&conn, "MED-1", "750", "Ambroxol jarabe", 60.0, 0.0);
        dispatch("movement", &json!({"type":"entrada_compra","sku":"MED-1","quantity":2,"lot":"VIEJO","expiry":day(-3),"reason":"Compra"}), &t, &conn, &mut s).unwrap();
        dispatch("movement", &json!({"type":"entrada_compra","sku":"MED-1","quantity":1,"lot":"NUEVO","expiry":day(100),"reason":"Compra"}), &t, &conn, &mut s).unwrap();
        // 1 pieza: sale del lote bueno, aunque el caducado venza antes
        dispatch("checkout", &json!({"clientId":"V1","items":[{"sku":"MED-1","qty":1}],"payments":{"Efectivo":60.0}}), &t, &conn, &mut s).unwrap();
        assert_eq!(lot_qty(&conn, "MED-1", "NUEVO"), 0.0);
        // ya solo hay caducadas: se rechaza el ticket completo y no se toca nada
        let before_moves = list_items(&conn, "moves").len();
        let err = dispatch("checkout", &json!({"clientId":"V2","items":[{"sku":"MED-1","qty":1}],"payments":{"Efectivo":60.0}}), &t, &conn, &mut s).unwrap_err();
        assert!(err.starts_with("CADUCADO:"), "{}", err);
        assert_eq!(stock_of(&conn, "MED-1"), 2.0);
        assert_eq!(lot_qty(&conn, "MED-1", "VIEJO"), 2.0);
        assert_eq!(list_items(&conn, "moves").len(), before_moves);
        assert!(get_item(&conn, "sales", "V2").is_none());
        // la merma del lote caducado si se puede
        let viejo = lots_of(&conn, "MED-1").into_iter().find(|l| clean_text(l.get("lot")) == "VIEJO").unwrap();
        dispatch("movement", &json!({"type":"merma","sku":"MED-1","quantity":2,"lotId":viejo["id"],"reason":"Caducado"}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "MED-1"), 0.0);
        assert_eq!(lot_qty(&conn, "MED-1", "VIEJO"), 0.0);
        lots_invariant(&conn, "MED-1");
    }

    #[test]
    fn lotes_cancelar_venta_regresa_al_mismo_lote() {
        let (conn, mut s, t) = farmacia();
        put(&conn, "MED-1", "750", "Omeprazol", 50.0, 0.0);
        dispatch("movement", &json!({"type":"entrada_compra","sku":"MED-1","quantity":2,"lot":"A","expiry":day(30),"reason":"Compra"}), &t, &conn, &mut s).unwrap();
        dispatch("movement", &json!({"type":"entrada_compra","sku":"MED-1","quantity":5,"lot":"B","expiry":day(300),"reason":"Compra"}), &t, &conn, &mut s).unwrap();
        dispatch("checkout", &json!({"clientId":"V1","items":[{"sku":"MED-1","qty":4}],"payments":{"Efectivo":200.0}}), &t, &conn, &mut s).unwrap();
        assert_eq!(lot_qty(&conn, "MED-1", "A"), 0.0);
        assert_eq!(lot_qty(&conn, "MED-1", "B"), 3.0);
        dispatch("cancel_sale", &json!({"id":"V1"}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "MED-1"), 7.0);
        assert_eq!(lot_qty(&conn, "MED-1", "A"), 2.0, "regresa al lote A, no al mas nuevo");
        assert_eq!(lot_qty(&conn, "MED-1", "B"), 5.0);
        lots_invariant(&conn, "MED-1");
    }

    #[test]
    fn lotes_eliminar_movimientos_y_conteo() {
        let (conn, mut s, t) = farmacia();
        put(&conn, "MED-1", "750", "Loratadina", 40.0, 3.0);
        let r = dispatch("movement", &json!({"type":"entrada_compra","sku":"MED-1","quantity":4,"lot":"L1","expiry":day(60),"reason":"Compra"}), &t, &conn, &mut s).unwrap();
        let entrada = clean_text(r["movement"].get("id"));
        let l1 = clean_text(lots_of(&conn, "MED-1")[0].get("id"));
        // salen 2 piezas del lote L1: ya no se puede eliminar la entrada completa
        dispatch("movement", &json!({"type":"merma","sku":"MED-1","quantity":2,"lotId":l1,"reason":"Roto"}), &t, &conn, &mut s).unwrap();
        let err = dispatch("delete_movement", &json!({"id": entrada}), &t, &conn, &mut s).unwrap_err();
        assert!(err.contains("ya salieron piezas"), "{}", err);
        assert_eq!(stock_of(&conn, "MED-1"), 5.0);
        assert_eq!(lot_qty(&conn, "MED-1", "L1"), 2.0);
        // una merma del lote y luego eliminarla: vuelve al mismo lote
        let r = dispatch("movement", &json!({"type":"merma","sku":"MED-1","quantity":1,"lotId":l1,"reason":"Roto"}), &t, &conn, &mut s).unwrap();
        assert_eq!(lot_qty(&conn, "MED-1", "L1"), 1.0);
        dispatch("delete_movement", &json!({"id": clean_text(r["movement"].get("id"))}), &t, &conn, &mut s).unwrap();
        assert_eq!(lot_qty(&conn, "MED-1", "L1"), 2.0);
        assert_eq!(stock_of(&conn, "MED-1"), 5.0);
        // entrada sin lote (va a "Sin lote") y conteos que encuentran menos: sale primero de "Sin lote"
        dispatch("movement", &json!({"type":"entrada_compra","sku":"MED-1","quantity":3,"reason":"Compra"}), &t, &conn, &mut s).unwrap();
        dispatch("count", &json!({"sku":"MED-1","countedStock":3}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "MED-1"), 3.0);
        assert_eq!(lot_qty(&conn, "MED-1", "L1"), 2.0, "el conteo saca primero lo que no tiene lote");
        dispatch("count", &json!({"sku":"MED-1","countedStock":1}), &t, &conn, &mut s).unwrap();
        assert_eq!(lot_qty(&conn, "MED-1", "L1"), 1.0);
        lots_invariant(&conn, "MED-1");
    }

    #[test]
    fn lotes_ordenes_del_panel_y_secuencia_larga() {
        let (conn, mut s, t) = farmacia();
        put(&conn, "MED-1", "750", "Naproxeno", 35.0, 2.0);
        dispatch("movement", &json!({"type":"entrada_compra","sku":"MED-1","quantity":5,"lot":"P1","expiry":day(20),"reason":"Compra"}), &t, &conn, &mut s).unwrap();
        // merma desde el panel: sale de "Sin lote" y luego del lote
        assert_eq!(apply_command(&conn, &json!({"id":"99999999-aaaa-4bbb-8ccc-000000000001","type":"stock_move","payload":{"internal_id":"MED-1","type":"merma","quantity":3,"reason":"Caducado"}})).0, "aplicado");
        assert_eq!(stock_of(&conn, "MED-1"), 4.0);
        assert_eq!(lot_qty(&conn, "MED-1", "P1"), 4.0);
        lots_invariant(&conn, "MED-1");
        // secuencia mezclada: la existencia siempre es la suma de sus movimientos y los lotes nunca la pasan
        for i in 0..20 {
            let sku = "MED-1";
            match i % 5 {
                0 => { dispatch("movement", &json!({"type":"entrada_compra","sku":sku,"quantity":3,"lot":format!("S{}", i % 3),"expiry":day(10 + i),"reason":"Compra"}), &t, &conn, &mut s).unwrap(); }
                1 => { let _ = dispatch("checkout", &json!({"clientId":format!("VS{}", i),"items":[{"sku":sku,"qty":2}],"payments":{"Efectivo":70.0}}), &t, &conn, &mut s); }
                2 => { dispatch("movement", &json!({"type":"entrada_compra","sku":sku,"quantity":1,"reason":"Compra"}), &t, &conn, &mut s).unwrap(); }
                3 => { let _ = dispatch("movement", &json!({"type":"salida_manual","sku":sku,"quantity":1,"reason":"Consumo"}), &t, &conn, &mut s); }
                _ => { let _ = dispatch("cancel_sale", &json!({"id":format!("VS{}", i - 3)}), &t, &conn, &mut s); }
            }
            lots_invariant(&conn, sku);
        }
        let moves = list_items(&conn, "moves");
        let mut ms: Vec<&Value> = moves.iter().filter(|m| clean_text(m.get("sku")) == "MED-1").collect();
        ms.sort_by(|a, b| clean_text(a.get("timestamp")).cmp(&clean_text(b.get("timestamp"))));
        let sum: f64 = ms.iter().map(|m| num_of(m.get("quantity"))).sum();
        assert!((2.0 + sum - stock_of(&conn, "MED-1")).abs() < 1e-9, "existencia = inicial + movimientos");
    }

    #[test]
    fn lotes_solo_el_admin_prende_el_modulo() {
        let (conn, mut s, t) = fresh();
        dispatch("save_user", &json!({"username":"5678","password":"5678","displayName":"Cajera","role":"cajero","active":true}), &t, &conn, &mut s).unwrap();
        let r = dispatch("login", &json!({"code":"5678"}), "", &conn, &mut s).unwrap();
        let tc = r["sessionToken"].as_str().unwrap().to_string();
        assert!(dispatch("pharmacy_set", &json!({"enabled": true}), &tc, &conn, &mut s).is_err());
        assert!(!pharmacy_enabled(&conn));
        dispatch("pharmacy_set", &json!({"enabled": true}), &t, &conn, &mut s).unwrap();
        assert!(pharmacy_enabled(&conn));
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM outbox WHERE store IN ('lots','pharmacy')", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "los lotes todavia no suben a la nube");
    }

    // ---------- preticket para el panel ----------

    #[test]
    fn preticket_limpia_y_calcula_el_total() {
        let lines: Vec<Value> = (0..250).map(|i| json!({"sku": format!("S{}", i), "barcode": "111", "name": "Agua", "qty": 1, "price": 1.5, "cost": 0.7})).collect();
        let t = preticket_clean(&json!({"items": lines, "cashier": "Ana", "heldCount": 2}));
        let items = t["items"].as_array().unwrap();
        assert_eq!(items.len(), PRETICKET_MAX_LINES, "se acota a 200 renglones");
        assert!(items[0].get("cost").is_none(), "el costo no sale de la caja");
        assert_eq!(t["total"].as_f64().unwrap(), 300.0);
        assert_eq!(t["cashier"], "Ana");
        assert_eq!(t["heldCount"], 2);
        let t2 = preticket_clean(&json!({"items": [{"sku":"A","name":"x".repeat(500),"qty":2,"price":12.345}, "basura", {"sku":"B","qty":-3,"price":10}]}));
        let items2 = t2["items"].as_array().unwrap();
        assert_eq!(items2.len(), 2, "lo que no es un renglón se ignora");
        assert_eq!(items2[0]["name"].as_str().unwrap().chars().count(), 120);
        assert_eq!(items2[1]["qty"].as_f64().unwrap(), 0.0, "una cantidad negativa queda en 0");
        assert_eq!(t2["total"].as_f64().unwrap(), 24.69);
        let vacio = preticket_clean(&json!({}));
        assert_eq!(vacio["items"].as_array().unwrap().len(), 0);
        assert_eq!(vacio["total"].as_f64().unwrap(), 0.0);
    }

    #[test]
    fn preticket_no_toca_inventario_ni_ventas_ni_la_cola() {
        let (conn, mut s, t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        dispatch("open_cash_register", &json!({"openingAmount": 100}), &t, &conn, &mut s).ok();
        let before_outbox = outbox_count(&conn);
        let before_moves = list_items(&conn, "moves").len();
        let before_sales = list_items(&conn, "sales").len();
        // la pantalla manda el ticket en curso varias veces mientras se arma
        let v1 = preticket_store(preticket_clean(&json!({"items": [{"sku":"BEB-0001","name":"Agua","qty":1,"price":12}]})));
        assert_eq!(preticket_set(json!({"items": [{"sku":"BEB-0001","name":"Agua","qty":3,"price":12}], "cashier":"Admin"}))["ok"], true);
        assert_eq!(preticket_set(json!("no es un ticket"))["ok"], false);
        let (last, v) = preticket_pending(Duration::ZERO).expect("hay una copia sin enviar");
        assert!(v > v1, "queda solo la copia más nueva");
        assert_eq!(last["items"][0]["qty"].as_f64().unwrap(), 3.0);
        assert_eq!(last["total"].as_f64().unwrap(), 36.0);
        preticket_mark_sent(v);
        assert!(preticket_pending(Duration::ZERO).is_none(), "ya enviada no se repite");
        assert_eq!(stock_of(&conn, "BEB-0001"), 10.0, "la existencia no se mueve");
        assert_eq!(outbox_count(&conn), before_outbox, "no se encola nada para la nube");
        assert_eq!(list_items(&conn, "moves").len(), before_moves);
        assert_eq!(list_items(&conn, "sales").len(), before_sales);
        // al cobrar, la venta descuenta igual que siempre
        dispatch("checkout", &json!({"clientId":"PRE-1","items":[{"sku":"BEB-0001","qty":3}],"payments":{"Efectivo":36.0}}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 7.0, "el cobro descuenta 3");
        assert_eq!(list_items(&conn, "sales").len(), before_sales + 1);
    }

    // ---------- caja en el celular por Wi-Fi ----------
    fn lan_req(method: &str, path: &str, dev: &str, body: Value) -> HttpReq {
        let mut headers = HashMap::new();
        if !dev.is_empty() { headers.insert("x-tp-lan".to_string(), dev.to_string()); }
        HttpReq { method: method.into(), path: path.into(), headers, body: body.to_string().into_bytes() }
    }
    fn lan_send(conn: &Connection, sessions: &mut HashMap<String, Session>, req: &HttpReq) -> (u16, Value) {
        let cell = std::cell::RefCell::new(sessions);
        let with_conn = |f: &mut dyn FnMut(&Connection, &mut HashMap<String, Session>) -> (u16, Value)| -> Option<(u16, Value)> {
            let mut s = cell.borrow_mut();
            Some(f(conn, &mut s))
        };
        let (status, _ct, body) = lan_route(req, &with_conn);
        (status, serde_json::from_slice(&body).unwrap_or(json!({})))
    }

    #[test]
    fn caja_celular_por_wifi() {
        let (conn, mut s, t) = fresh();
        put(&conn, "BEB-0001", "7501000000011", "Agua 600", 12.0, 10.0);
        dispatch("open_cash_register", &json!({"openingAmount":0}), &t, &conn, &mut s).unwrap();
        if let Ok(mut g) = LAN_GUARD.lock() { g.fails = 0; g.locked_until = 0; }

        // apagada: no enlaza ni deja vender
        let (st, _) = lan_send(&conn, &mut s, &lan_req("POST", "/api/pair", "", json!({"code":"000000"})));
        assert_eq!(st, 403);
        // la pagina se sirve sin enlace (no trae datos)
        let (st, _ct, body) = lan_route(&lan_req("GET", "/", "", json!({})), &|_f| None);
        assert_eq!(st, 200);
        assert!(String::from_utf8_lossy(&body).contains("backend_call"));

        // solo el administrador la prende
        dispatch("save_user", &json!({"username":"5555","password":"5555","displayName":"Caja","role":"cajero","active":true}), &t, &conn, &mut s).ok();
        let r = dispatch("login", &json!({"code":"5555"}), "", &conn, &mut s).unwrap();
        let ct = r["sessionToken"].as_str().expect("el cajero de prueba entra").to_string();
        assert!(dispatch("lan_set", &json!({"enabled":true}), &ct, &conn, &mut s).is_err());
        assert!(dispatch("lan_status", &json!({}), &ct, &conn, &mut s).is_err());
        let st_on = dispatch("lan_set", &json!({"enabled":true}), &t, &conn, &mut s).unwrap();
        let code = st_on["code"].as_str().unwrap().to_string();
        assert_eq!(code.len(), 6);
        // el codigo nunca viaja a la nube
        assert!(!SYNC_STORES.contains(&"lan"));

        // codigo malo
        let (st, _) = lan_send(&conn, &mut s, &lan_req("POST", "/api/pair", "", json!({"code":"x"})));
        assert_eq!(st, 401);
        // codigo bueno
        let (st, r) = lan_send(&conn, &mut s, &lan_req("POST", "/api/pair", "", json!({"code": code, "name":"Mi celular"})));
        assert_eq!(st, 200, "{}", r);
        let dev = r["token"].as_str().unwrap().to_string();
        assert_eq!(dispatch("lan_status", &json!({}), &t, &conn, &mut s).unwrap()["devices"], json!(1));

        // sin enlace no responde datos
        let (st, _) = lan_send(&conn, &mut s, &lan_req("POST", "/api/call", "", json!({"op":"data"})));
        assert_eq!(st, 401);
        let (st, _) = lan_send(&conn, &mut s, &lan_req("POST", "/api/call", "f".repeat(64).as_str(), json!({"op":"data"})));
        assert_eq!(st, 401);

        // entra con su PIN y vende en la misma base
        let (st, r) = lan_send(&conn, &mut s, &lan_req("POST", "/api/call", &dev, json!({"op":"login","payload":{"code":"1234"}})));
        assert_eq!(st, 200);
        let ptoken = r["sessionToken"].as_str().unwrap().to_string();
        let (_, r) = lan_send(&conn, &mut s, &lan_req("POST", "/api/call", &dev, json!({"op":"checkout","sessionToken":ptoken,"payload":{"clientId":"CEL-1","items":[{"sku":"BEB-0001","qty":2}],"payments":{"Efectivo":24.0},"terminal":"Otra"}})));
        assert_eq!(r["ok"], json!(true), "{}", r);
        let sale = get_item(&conn, "sales", "CEL-1").unwrap();
        assert_eq!(sale["terminal"], json!("Celular"));
        assert_eq!(sale["notes"], json!("Venta desde celular"));
        assert_eq!(stock_of(&conn, "BEB-0001"), 8.0);
        // la venta queda en la cola de la nube como cualquier otra
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM outbox WHERE store='sales' AND id='CEL-1'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        // mismas reglas: no vende lo que no hay
        let (_, r) = lan_send(&conn, &mut s, &lan_req("POST", "/api/call", &dev, json!({"op":"checkout","sessionToken":ptoken,"payload":{"clientId":"CEL-2","items":[{"sku":"BEB-0001","qty":50}],"payments":{"Efectivo":600.0}}})));
        assert_eq!(r["ok"], json!(false));
        assert_eq!(stock_of(&conn, "BEB-0001"), 8.0);
        // lo que no es vender se hace en la PC
        for op in ["save_product", "delete_product", "movement", "cash_cut", "lan_set", "lan_status", "save_settings", "setup_admin", "cancel_sale"] {
            let (_, r) = lan_send(&conn, &mut s, &lan_req("POST", "/api/call", &dev, json!({"op":op,"sessionToken":ptoken,"payload":{"enabled":true}})));
            assert_eq!(r["ok"], json!(false), "{} no debe pasar", op);
        }
        assert!(lan_enabled(&conn));
        // venta en la PC: sin marca de celular
        dispatch("checkout", &json!({"clientId":"PC-1","items":[{"sku":"BEB-0001","qty":1}],"payments":{"Efectivo":12.0}}), &t, &conn, &mut s).unwrap();
        assert!(get_item(&conn, "sales", "PC-1").unwrap().get("terminal").is_none());

        // codigo nuevo: el celular enlazado queda fuera
        dispatch("lan_set", &json!({"newCode":true}), &t, &conn, &mut s).unwrap();
        let (st, _) = lan_send(&conn, &mut s, &lan_req("POST", "/api/call", &dev, json!({"op":"data","sessionToken":ptoken})));
        assert_eq!(st, 401);
        // apagada: tampoco
        dispatch("lan_set", &json!({"enabled":false}), &t, &conn, &mut s).unwrap();
        assert_eq!(dispatch("lan_status", &json!({}), &t, &conn, &mut s).unwrap()["code"], json!(""));

        // 5 intentos malos bloquean
        dispatch("lan_set", &json!({"enabled":true}), &t, &conn, &mut s).unwrap();
        for _ in 0..5 { lan_send(&conn, &mut s, &lan_req("POST", "/api/pair", "", json!({"code":"999999x"}))); }
        let good = dispatch("lan_status", &json!({}), &t, &conn, &mut s).unwrap()["code"].as_str().unwrap().to_string();
        let (st, _) = lan_send(&conn, &mut s, &lan_req("POST", "/api/pair", "", json!({"code": good})));
        assert_eq!(st, 429);
        if let Ok(mut g) = LAN_GUARD.lock() { g.fails = 0; g.locked_until = 0; }
        // rutas desconocidas
        assert_eq!(lan_route(&lan_req("GET", "/../secreto", "", json!({})), &|_f| None).0, 404);
        assert_eq!(lan_route(&lan_req("DELETE", "/api/call", "", json!({})), &|_f| None).0, 405);
    }

    // ---------- ordenes del panel (Fase 4) ----------
    fn orden(sku: &str, before: Value, after: Value) -> Value {
        json!({"id": "c1", "type": "product_edit", "payload": {"internal_id": sku, "before": before, "after": after}})
    }

    #[test]
    fn orden_del_panel_cambia_datos_y_jamas_la_existencia() {
        let (conn, _s, _t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        let antes = get_item(&conn, "products", "BEB-0001").unwrap();
        let cola = outbox_count(&conn);
        let (st, why) = apply_command(&conn, &orden("BEB-0001", json!({"price": 12.0, "cost": antes["cost"], "min_stock": 1, "name": "Agua"}), json!({"price": 15.5, "cost": 7.25, "min_stock": 4, "name": "Agua 600"})));
        assert_eq!((st, why.as_str()), ("aplicado", ""));
        let p = get_item(&conn, "products", "BEB-0001").unwrap();
        assert_eq!(num_of(p.get("price")), 15.5);
        assert_eq!(num_of(p.get("cost")), 7.25);
        assert_eq!(num_of(p.get("minStock")), 4.0);
        assert_eq!(clean_text(p.get("name")), "Agua 600");
        // el IVA desglosado se mantiene coherente, igual que al guardar desde la caja
        assert_eq!(num_of(p.get("priceIva")), iva_parts(15.5).0);
        assert_eq!(num_of(p.get("costWithoutIva")), iva_parts(7.25).1);
        assert_eq!(stock_of(&conn, "BEB-0001"), 10.0);
        assert_eq!(p["barcode"], antes["barcode"]);
        assert_eq!(p["sku"], antes["sku"]);
        assert!(outbox_count(&conn) >= cola, "el cambio debe subir a la nube");
    }

    #[test]
    fn orden_con_existencia_o_campo_ajeno_se_rechaza_entera() {
        let (conn, _s, _t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        for campo in ["stock", "barcode", "sku", "active"] {
            let (st, why) = apply_command(&conn, &orden("BEB-0001", json!({"price": 12.0}), json!({"price": 20.0, campo: 99})));
            assert_eq!(st, "rechazado", "{}", campo);
            assert!(why.contains("no permitido"), "{}", why);
        }
        let p = get_item(&conn, "products", "BEB-0001").unwrap();
        assert_eq!(num_of(p.get("price")), 12.0);
        assert_eq!(stock_of(&conn, "BEB-0001"), 10.0);
    }

    #[test]
    fn orden_no_pisa_lo_que_cambio_en_la_caja() {
        let (conn, _s, _t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        let (st, why) = apply_command(&conn, &orden("BEB-0001", json!({"price": 11.0}), json!({"price": 20.0})));
        assert_eq!(st, "rechazado");
        assert!(why.contains("precio"), "{}", why);
        assert_eq!(num_of(get_item(&conn, "products", "BEB-0001").unwrap().get("price")), 12.0);
    }

    #[test]
    fn orden_repetida_no_cuenta_dos_veces() {
        let (conn, _s, _t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        let c = orden("BEB-0001", json!({"price": 12.0}), json!({"price": 20.0}));
        assert_eq!(apply_command(&conn, &c).0, "aplicado");
        let seq = cloud_state(&conn)["remoteSeq"].as_i64();
        assert_eq!(apply_command(&conn, &c).0, "aplicado", "ya aplicada: se confirma sin error");
        assert_eq!(cloud_state(&conn)["remoteSeq"].as_i64(), seq);
    }

    #[test]
    fn orden_valida_producto_valores_y_categoria() {
        let (conn, mut s, t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        dispatch("save_catalog", &json!({"kind":"category","name":"Bebidas"}), &t, &conn, &mut s).unwrap();
        dispatch("save_catalog", &json!({"kind":"category","name":"Botanas"}), &t, &conn, &mut s).unwrap();
        assert!(apply_command(&conn, &orden("NO-EXISTE", json!({"price": 1.0}), json!({"price": 2.0}))).1.contains("ya no existe"));
        assert_eq!(apply_command(&conn, &orden("BEB-0001", json!({"price": 12.0}), json!({"price": -1.0}))).0, "rechazado");
        assert_eq!(apply_command(&conn, &orden("BEB-0001", json!({"name": "Agua"}), json!({"name": "   "}))).0, "rechazado");
        assert!(apply_command(&conn, &orden("BEB-0001", json!({"category": "Bebidas"}), json!({"category": "Inventada"}))).1.contains("no existe"));
        assert_eq!(apply_command(&conn, &orden("BEB-0001", json!({"category": "Bebidas"}), json!({"category": "Botanas"}))).0, "aplicado");
        assert_eq!(apply_command(&conn, &json!({"type": "algo_nuevo", "payload": {}})).0, "rechazado");
    }

    fn venta_panel(id: &str, items: Value, pm: &str) -> Value {
        json!({"id": id, "type": "sale_create", "payload": {"items": items, "paymentMethod": pm, "by": "dueno@correo.com"}})
    }

    #[test]
    fn venta_desde_el_panel_con_las_reglas_de_la_caja() {
        let (conn, mut s, t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.5, 10.0);
        put(&conn, "BEB-0002", "222", "Refresco", 20.0, 1.0);
        // caja cerrada: se rechaza y no toca nada
        let (st, why) = apply_command(&conn, &venta_panel("v1", json!([{"sku":"BEB-0001","qty":2}]), "Efectivo"));
        assert_eq!(st, "rechazado");
        assert!(why.contains("abrir la caja"), "{}", why);
        assert_eq!(stock_of(&conn, "BEB-0001"), 10.0);
        dispatch("open_cash_register", &json!({"openingAmount":0}), &t, &conn, &mut s).unwrap();
        // venta normal: precio de la caja (aunque el panel mande otro), descuenta y queda marcada
        let cola = outbox_count(&conn);
        let seq = cloud_state(&conn)["remoteSeq"].as_i64().unwrap_or(0);
        let (st, why) = apply_command(&conn, &venta_panel("v2", json!([{"sku":"BEB-0001","qty":2,"price":0.01}]), "Tarjeta"));
        assert_eq!((st, why.as_str()), ("aplicado", ""));
        let sale = get_item(&conn, "sales", "SALE-PANEL-v2").expect("la venta existe");
        assert_eq!(num_of(sale.get("total")), 25.0);
        assert_eq!(clean_text(sale.get("paymentMethod")), "Tarjeta");
        assert_eq!(clean_text(sale.get("terminal")), "Panel");
        assert_eq!(clean_text(sale.get("notes")), "Venta desde el panel");
        assert_eq!(clean_text(sale.get("user")), "Panel: dueno@correo.com");
        assert_eq!(stock_of(&conn, "BEB-0001"), 8.0);
        assert!(outbox_count(&conn) > cola, "la venta debe subir a la nube");
        assert_eq!(cloud_state(&conn)["remoteSeq"].as_i64().unwrap_or(0), seq + 1, "la pantalla de la caja se entera");
        let movs: Vec<Value> = list_items(&conn, "moves").into_iter().filter(|m| clean_text(m.get("reference")) == "SALE-PANEL-v2").collect();
        assert_eq!(movs.len(), 1);
        assert_eq!(clean_text(movs[0].get("user")), "Panel: dueno@correo.com");
        // la misma orden otra vez: no cobra ni descuenta doble
        assert_eq!(apply_command(&conn, &venta_panel("v2", json!([{"sku":"BEB-0001","qty":2}]), "Tarjeta")).0, "aplicado");
        assert_eq!(stock_of(&conn, "BEB-0001"), 8.0);
        // no alcanza uno: se rechaza el ticket completo
        let (st, _) = apply_command(&conn, &venta_panel("v3", json!([{"sku":"BEB-0001","qty":1},{"sku":"BEB-0002","qty":5}]), "Efectivo"));
        assert_eq!(st, "rechazado");
        assert!(get_item(&conn, "sales", "SALE-PANEL-v3").is_none());
        assert_eq!(stock_of(&conn, "BEB-0001"), 8.0);
        assert_eq!(stock_of(&conn, "BEB-0002"), 1.0);
        // datos malos
        assert!(apply_command(&conn, &venta_panel("v4", json!([{"sku":"BEB-0001","qty":1}]), "Vales")).1.contains("Forma de pago"));
        assert_eq!(apply_command(&conn, &venta_panel("v5", json!([{"sku":"BEB-0001","qty":-1}]), "Efectivo")).0, "rechazado");
        assert_eq!(apply_command(&conn, &venta_panel("v6", json!([{"sku":"NO-EXISTE","qty":1}]), "Efectivo")).0, "rechazado");
        assert_eq!(apply_command(&conn, &venta_panel("v7", json!([]), "Efectivo")).0, "rechazado");
        patch_item(&conn, "products", "BEB-0002", &json!({"active": false})).unwrap();
        assert!(apply_command(&conn, &venta_panel("v8", json!([{"sku":"BEB-0002","qty":1}]), "Efectivo")).1.contains("desactivado"));
        // una venta normal de la caja sigue igual
        let r = dispatch("checkout", &json!({"items":[{"sku":"BEB-0001","qty":1}],"paymentMethod":"Efectivo","terminal":"Panel"}), &t, &conn, &mut s).unwrap();
        assert!(r["sale"].get("terminal").is_none(), "la caja no puede hacerse pasar por el panel");
        assert_eq!(stock_of(&conn, "BEB-0001"), 7.0);
    }

    fn mov(id: &str, sku: &str, mtype: &str, qty: f64) -> Value {
        json!({"id": id, "type": "stock_move", "payload": {"internal_id": sku, "type": mtype, "quantity": qty, "reason": "Compra al proveedor", "by": "dueno@correo.com"}})
    }

    #[test]
    fn movimiento_del_panel_suma_o_resta_sin_pisar_ventas() {
        let (conn, _s, _t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        put(&conn, "BEB-0002", "222", "Refresco", 18.0, 5.0);
        // la caja vendio 3 mientras la orden esperaba: la entrada suma sobre lo que hay HOY
        patch_item(&conn, "products", "BEB-0001", &json!({"stock": 7.0})).unwrap();
        assert_eq!(apply_command(&conn, &mov("11111111-aaaa-4bbb-8ccc-000000000001", "BEB-0001", "entrada_compra", 12.0)), ("aplicado", String::new()));
        assert_eq!(stock_of(&conn, "BEB-0001"), 19.0);
        assert_eq!(apply_command(&conn, &mov("11111111-aaaa-4bbb-8ccc-000000000002", "BEB-0001", "merma", 2.0)).0, "aplicado");
        // v0.2.18: una salida mayor a lo que hay se rechaza y no toca nada
        let (st, why) = apply_command(&conn, &mov("11111111-aaaa-4bbb-8ccc-000000000003", "BEB-0001", "salida_manual", 20.0));
        assert_eq!(st, "rechazado");
        assert!(why.contains("existencia"), "{}", why);
        assert_eq!(stock_of(&conn, "BEB-0001"), 17.0);
        assert!(get_item(&conn, "moves", "MOV-PANEL-11111111-aaaa-4bbb-8ccc-000000000003").is_none());
        assert_eq!(apply_command(&conn, &mov("11111111-aaaa-4bbb-8ccc-000000000004", "BEB-0001", "salida_manual", 17.0)).0, "aplicado", "sacar todo lo que hay si se puede");
        assert_eq!(stock_of(&conn, "BEB-0001"), 0.0);
        let m = get_item(&conn, "moves", "MOV-PANEL-11111111-aaaa-4bbb-8ccc-000000000001").unwrap();
        assert_eq!((num_of(m.get("stockBefore")), num_of(m.get("stockAfter")), num_of(m.get("quantity"))), (7.0, 19.0, 12.0));
        assert_eq!(clean_text(m.get("user")), "Panel: dueno@correo.com");
        assert_eq!(clean_text(m.get("reason")), "Compra al proveedor");
        assert_eq!(stock_of(&conn, "BEB-0002"), 5.0, "los demás productos no cambian");
        let p = get_item(&conn, "products", "BEB-0001").unwrap();
        assert_eq!((num_of(p.get("price")), clean_text(p.get("name")), clean_text(p.get("barcode"))), (12.0, "Agua".to_string(), "111".to_string()));
    }

    #[test]
    fn movimiento_repetido_no_cuenta_doble_y_lo_invalido_se_rechaza() {
        let (conn, _s, _t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        let c = mov("22222222-aaaa-4bbb-8ccc-000000000001", "BEB-0001", "entrada_compra", 5.0);
        assert_eq!(apply_command(&conn, &c).0, "aplicado");
        assert_eq!(apply_command(&conn, &c).0, "aplicado", "repetida: se confirma sin volver a sumar");
        assert_eq!(stock_of(&conn, "BEB-0001"), 15.0);
        for (t, q) in [("ajuste_conteo", 3.0), ("entrada_compra", 0.0), ("entrada_compra", -4.0), ("salida_manual", f64::INFINITY), ("venta", 1.0)] {
            assert_eq!(apply_command(&conn, &mov("22222222-aaaa-4bbb-8ccc-000000000009", "BEB-0001", t, q)).0, "rechazado", "{} {}", t, q);
        }
        let mut sin_motivo = mov("22222222-aaaa-4bbb-8ccc-000000000008", "BEB-0001", "entrada_compra", 1.0);
        sin_motivo["payload"]["reason"] = json!("  ");
        assert!(apply_command(&conn, &sin_motivo).1.contains("motivo"));
        assert!(apply_command(&conn, &mov("22222222-aaaa-4bbb-8ccc-000000000007", "NO-EXISTE", "entrada_compra", 1.0)).1.contains("ya no existe"));
        assert_eq!(stock_of(&conn, "BEB-0001"), 15.0);
    }

    #[test]
    fn desactivar_desde_el_panel_oculta_sin_borrar() {
        let (conn, _s, _t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        let c = |a: bool| json!({"id": "x", "type": "product_active", "payload": {"internal_id": "BEB-0001", "active": a}});
        assert_eq!(apply_command(&conn, &c(false)).0, "aplicado");
        let p = get_item(&conn, "products", "BEB-0001").unwrap();
        assert_eq!(p["active"], json!(false));
        assert_eq!((stock_of(&conn, "BEB-0001"), clean_text(p.get("name"))), (10.0, "Agua".to_string()));
        let seq = cloud_state(&conn)["remoteSeq"].as_i64();
        assert_eq!(apply_command(&conn, &c(false)).0, "aplicado");
        assert_eq!(cloud_state(&conn)["remoteSeq"].as_i64(), seq, "repetida: no cambia nada");
        assert_eq!(apply_command(&conn, &c(true)).0, "aplicado");
        assert_eq!(get_item(&conn, "products", "BEB-0001").unwrap()["active"], json!(true));
        assert_eq!(apply_command(&conn, &json!({"id": "x", "type": "product_active", "payload": {"internal_id": "BEB-0001"}})).0, "rechazado");
    }

    #[test]
    fn alta_desde_el_panel_crea_una_vez_y_respeta_codigos_unicos() {
        let (conn, mut s, t) = fresh();
        put(&conn, "BEB-0001", "0111", "Agua", 12.0, 10.0);
        dispatch("save_catalog", &json!({"kind":"category","name":"Botanas"}), &t, &conn, &mut s).unwrap();
        let alta = |id: &str, code: &str, cat: &str| json!({"id": id, "type": "product_create", "payload": {"barcode": code, "name": "Papas 45 g", "category": cat, "cost": 10.5, "price": 18.0, "min_stock": 3}});
        let id = "33333333-aaaa-4bbb-8ccc-0000000000ab";
        assert_eq!(apply_command(&conn, &alta(id, "750100", "botanas")), ("aplicado", String::new()));
        assert_eq!(apply_command(&conn, &alta(id, "750100", "botanas")).0, "aplicado", "repetida: no crea otro");
        assert_eq!(count(&conn), 2);
        let p = get_item(&conn, "products", "PW33333333AAAA4BBB8CCC0000000000AB").unwrap();
        assert_eq!((clean_text(p.get("name")), clean_text(p.get("category")), clean_text(p.get("barcode"))), ("Papas 45 g".to_string(), "Botanas".to_string(), "750100".to_string()));
        assert_eq!((num_of(p.get("stock")), num_of(p.get("price")), num_of(p.get("cost")), num_of(p.get("minStock"))), (0.0, 18.0, 10.5, 3.0));
        assert_eq!(num_of(p.get("priceIva")), iva_parts(18.0).0);
        assert_eq!(p["active"], json!(true));
        // código ya usado (con o sin ceros) se rechaza y dice de quién es
        let why = apply_command(&conn, &alta("33333333-aaaa-4bbb-8ccc-0000000000ac", "111", "Botanas")).1;
        assert!(why.contains("Agua"), "{}", why);
        assert!(apply_command(&conn, &alta("33333333-aaaa-4bbb-8ccc-0000000000ad", "999", "Inventada")).1.contains("categoría"));
        assert!(apply_command(&conn, &alta("33333333-aaaa-4bbb-8ccc-0000000000ae", "  ", "Botanas")).1.contains("obligatorio"));
        assert_eq!(count(&conn), 2);
        assert_eq!(stock_of(&conn, "BEB-0001"), 10.0, "el producto que ya existía queda intacto");
    }

    #[test]
    fn kardex_muestra_los_movimientos_del_producto_sin_cambiar_nada() {
        let (conn, mut s, t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        put(&conn, "BEB-0002", "222", "Refresco", 18.0, 5.0);
        dispatch("open_cash_register", &json!({"openingAmount":0}), &t, &conn, &mut s).unwrap();
        dispatch("checkout", &json!({"clientId":"K1","items":[{"sku":"BEB-0001","qty":3},{"sku":"BEB-0002","qty":1}],"payments":{"Efectivo":54.0}}), &t, &conn, &mut s).unwrap();
        assert_eq!(apply_command(&conn, &json!({"id":"77777777-aaaa-4bbb-8ccc-000000000001","type":"stock_move","payload":{"internal_id":"BEB-0001","type":"entrada_compra","quantity":6,"reason":"Compra"}})).0, "aplicado");
        assert_eq!(apply_command(&conn, &json!({"id":"77777777-aaaa-4bbb-8ccc-000000000002","type":"stock_move","payload":{"internal_id":"BEB-0001","type":"merma","quantity":2,"reason":"Rota"}})).0, "aplicado");
        let before = snapshot(&conn);
        let k = dispatch("product_kardex", &json!({"sku":"BEB-0001"}), &t, &conn, &mut s).unwrap();
        assert_eq!(before, snapshot(&conn), "el kardex solo lee");
        let rows = k["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 3, "solo los de ese producto");
        assert!(rows.iter().all(|m| m["sku"] == "BEB-0001"));
        assert_eq!((k["totals"]["ventas"].as_f64(), k["totals"]["entradas"].as_f64(), k["totals"]["salidas"].as_f64()), (Some(3.0), Some(6.0), Some(2.0)));
        assert_eq!(k["product"]["stock"].as_f64(), Some(11.0));
        // del más nuevo al más viejo y la existencia encadena
        assert_eq!(num_of(rows[0].get("stockAfter")), 11.0);
        assert_eq!(num_of(rows[2].get("stockBefore")), 10.0);
        // el rango de fechas filtra
        let k = dispatch("product_kardex", &json!({"sku":"BEB-0001","from":"2000-01-01T00:00:00Z","to":"2000-01-02T00:00:00Z"}), &t, &conn, &mut s).unwrap();
        assert_eq!(k["rows"].as_array().unwrap().len(), 0);
        assert!(dispatch("product_kardex", &json!({}), &t, &conn, &mut s).is_err());
        assert!(dispatch("product_kardex", &json!({"sku":"BEB-0001"}), "token-falso", &conn, &mut s).is_err());
    }

    // ---------- usuarios desde el panel (v0.2.17) ----------
    fn user_cmd(id: &str, payload: Value) -> Value { json!({"id": id, "type": "user_save", "payload": payload}) }
    fn uid_of(conn: &Connection, username: &str) -> String { clean_text(get_item(conn, "users", username).unwrap().get("uid")) }
    fn can_login(conn: &Connection, s: &mut HashMap<String, Session>, code: &str) -> bool {
        dispatch("login", &json!({"code": code}), "", conn, s).map(|r| r.get("sessionToken").is_some()).unwrap_or(false)
    }

    #[test]
    fn el_pin_nunca_sale_de_la_caja_y_las_cajas_viejas_reciben_identificador() {
        let (conn, mut s, t) = fresh();
        // usuario de una caja vieja: sin identificador
        let mut old = get_item(&conn, "users", "1234").unwrap();
        old.as_object_mut().unwrap().remove("uid");
        create_item(&conn, "users", "1234", &old).unwrap();
        clear_outbox(&conn);
        outbox_enqueue_all(&conn).unwrap();
        let (batch, _) = build_push_batch(&conn, PUSH_BATCH);
        assert_eq!(batch["users"].as_array().unwrap().len(), 0, "sin identificador no se envía");
        let hash = clean_text(old.get("passwordHash"));
        assign_user_uids(&conn).unwrap();
        let now = get_item(&conn, "users", "1234").unwrap();
        assert!(clean_text(now.get("uid")).starts_with("U-"));
        assert_eq!(clean_text(now.get("passwordHash")), hash, "el PIN y la contraseña no cambian");
        assert!(can_login(&conn, &mut s, "1234"));
        let (batch, _) = build_push_batch(&conn, PUSH_BATCH);
        let text = batch.to_string();
        assert!(!text.contains("\"1234\""), "{}", text);
        assert_eq!(batch["users"][0]["display_name"], "Admin");
        // un usuario sin nombre (queda igual a su PIN) no manda el PIN como nombre
        dispatch("save_user", &json!({"username":"5678","password":"5678","role":"cajero"}), &t, &conn, &mut s).unwrap();
        let (batch, _) = build_push_batch(&conn, PUSH_BATCH);
        assert!(!batch.to_string().contains("5678"));
    }

    #[test]
    fn alta_y_cambios_de_usuario_desde_el_panel() {
        let (conn, mut s, t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        let before = list_items(&conn, "products");
        // alta
        let alta = user_cmd("88888888-aaaa-4bbb-8ccc-000000000001", json!({"display_name":"Rosa","role":"cajero","pin":"4321","by":"dueno@x.com"}));
        assert_eq!(apply_command(&conn, &alta), ("aplicado", String::new()));
        assert_eq!(apply_command(&conn, &alta).0, "aplicado", "repetida: no crea otra");
        assert_eq!(list_items(&conn, "users").len(), 2);
        assert!(can_login(&conn, &mut s, "4321"));
        let rosa = uid_of(&conn, "4321");
        // PIN repetido, PIN corto y sin nombre se rechazan
        assert!(apply_command(&conn, &user_cmd("88888888-aaaa-4bbb-8ccc-000000000002", json!({"display_name":"Otro","role":"cajero","pin":"1234"}))).1.contains("PIN ya lo usa"));
        assert!(apply_command(&conn, &user_cmd("88888888-aaaa-4bbb-8ccc-000000000003", json!({"display_name":"Otro","role":"cajero","pin":"12"}))).1.contains("PIN debe"));
        assert!(apply_command(&conn, &user_cmd("88888888-aaaa-4bbb-8ccc-000000000004", json!({"display_name":" ","role":"cajero","pin":"9999"}))).1.contains("vacío"));
        // cambiar PIN: el viejo deja de servir y su sesión se cierra; el identificador se conserva
        let tok = dispatch("login", &json!({"code":"4321"}), "", &conn, &mut s).unwrap()["sessionToken"].as_str().unwrap().to_string();
        let pin = user_cmd("88888888-aaaa-4bbb-8ccc-000000000005", json!({"uid": rosa, "old": {"display_name":"Rosa","role":"cajero","active":true}, "display_name":"Rosa M.","role":"encargado","pin":"7777"}));
        assert_eq!(apply_command(&conn, &pin), ("aplicado", String::new()));
        assert!(!can_login(&conn, &mut s, "4321"));
        assert!(can_login(&conn, &mut s, "7777"));
        assert!(dispatch("data", &json!({}), &tok, &conn, &mut s).is_err(), "la sesión con el PIN viejo se cierra");
        let r = get_item(&conn, "users", "7777").unwrap();
        assert_eq!((clean_text(r.get("uid")), clean_text(r.get("displayName")), clean_text(r.get("role"))), (rosa.clone(), "Rosa M.".to_string(), "encargado".to_string()));
        assert!(get_item(&conn, "users", "4321").is_none());
        // el cambio de PIN no viaja como baja
        let (batch, _) = build_push_batch(&conn, PUSH_BATCH);
        let mine: Vec<&Value> = batch["users"].as_array().unwrap().iter().filter(|u| u["username"] == json!(rosa)).collect();
        assert!(mine.iter().all(|u| u.get("deleted").is_none()), "{:?}", mine);
        assert!(!batch.to_string().contains("7777") && !batch.to_string().contains("4321"));
        // si cambió en la caja mientras esperaba, se rechaza
        let stale = user_cmd("88888888-aaaa-4bbb-8ccc-000000000006", json!({"uid": rosa, "old": {"display_name":"Rosa","role":"cajero"}, "display_name":"X","role":"cajero"}));
        assert!(apply_command(&conn, &stale).1.contains("cambió en la caja"));
        // desactivar: ya no entra, se conserva
        let off = user_cmd("88888888-aaaa-4bbb-8ccc-000000000007", json!({"uid": rosa, "old": {"active":true}, "display_name":"Rosa M.","role":"encargado","active":false}));
        assert_eq!(apply_command(&conn, &off).0, "aplicado");
        assert!(!can_login(&conn, &mut s, "7777"));
        assert!(get_item(&conn, "users", "7777").is_some());
        // nunca sin administrador activo
        let admin = uid_of(&conn, "1234");
        let why = apply_command(&conn, &user_cmd("88888888-aaaa-4bbb-8ccc-000000000008", json!({"uid": admin, "display_name":"Admin","role":"cajero"}))).1;
        assert!(why.contains("administrador"), "{}", why);
        assert_eq!(clean_text(get_item(&conn, "users", "1234").unwrap().get("role")), "admin", "todo o nada");
        assert!(can_login(&conn, &mut s, "1234"));
        // productos intactos y se sigue cobrando
        assert_eq!(before, list_items(&conn, "products"));
        dispatch("open_cash_register", &json!({"openingAmount":0}), &t, &conn, &mut s).unwrap();
        dispatch("checkout", &json!({"clientId":"S-U","items":[{"sku":"BEB-0001","qty":1}],"payments":{"Efectivo":12.0}}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 9.0);
    }

    #[test]
    fn permisos_desde_el_panel() {
        let (conn, mut s, t) = fresh();
        let cmd = |id: &str, before: Value, after: Value| json!({"id": id, "type": "role_permissions", "payload": {"before": before, "after": after}});
        assert_eq!(apply_command(&conn, &cmd("p1", json!({"cajero":{"products":false}}), json!({"cajero":{"products":true}}))).0, "aplicado");
        let p = read_role_permissions(&conn);
        assert_eq!((p["cajero"]["products"].clone(), p["cajero"]["cashcut"].clone(), p["encargado"]["products"].clone()), (json!(true), json!(true), json!(true)));
        // repetida: no hace nada
        assert_eq!(apply_command(&conn, &cmd("p1", json!({"cajero":{"products":false}}), json!({"cajero":{"products":true}}))).0, "aplicado");
        // vieja (en la caja ya cambió) se rechaza
        dispatch("save_role_permissions", &json!({"permissions":{"cajero":{"products":false,"cashcut":true},"encargado":{}}}), &t, &conn, &mut s).unwrap();
        assert!(apply_command(&conn, &cmd("p2", json!({"cajero":{"cashcut":false}}), json!({"cajero":{"cashcut":true,"settings":true}}))).1.contains("cambiaron"));
        assert!(apply_command(&conn, &cmd("p3", json!({}), json!({"admin":{"products":false}}))).1.contains("no permitido"));
        assert!(apply_command(&conn, &cmd("p4", json!({}), json!({"cajero":{"checkout":false}}))).1.contains("no reconocido"));
    }

    // ---------- catalogos desde el panel (v0.2.16) ----------
    fn cat_cmd(id: &str, payload: Value) -> Value { json!({"id": id, "type": "catalog_save", "payload": payload}) }

    #[test]
    fn renombrar_categoria_cambia_solo_ese_campo_en_sus_productos() {
        let (conn, mut s, t) = fresh();
        dispatch("save_catalog", &json!({"kind":"category","name":"Bebidas"}), &t, &conn, &mut s).unwrap();
        dispatch("save_catalog", &json!({"kind":"category","name":"Botanas"}), &t, &conn, &mut s).unwrap();
        put(&conn, "BEB-0001", "0111", "Agua", 12.0, 10.0);
        put(&conn, "BEB-0002", "222", "Refresco", 18.0, 4.0);
        create_item(&conn, "products", "BOT-0001", &json!({"sku":"BOT-0001","barcode":"333","name":"Papas","category":"Botanas","stock":5,"price":15,"cost":8,"active":true})).unwrap();
        let before: Vec<Value> = list_items(&conn, "products");
        let cmd = cat_cmd("44444444-aaaa-4bbb-8ccc-000000000001", json!({"kind":"category","id":"bebidas","old_name":"Bebidas","name":"Bebidas frías","description":"Refrigerador","by":"dueño@x.com"}));
        assert_eq!(apply_command(&conn, &cmd), ("aplicado", String::new()));
        let cat = get_item(&conn, "categories", "bebidas").unwrap();
        assert_eq!(clean_text(cat.get("name")), "Bebidas frías");
        assert_eq!(clean_text(cat.get("description")), "Refrigerador");
        for b in &before {
            let sku = clean_text(b.get("sku"));
            let a = get_item(&conn, "products", &sku).unwrap();
            // precio, código, nombre y existencia idénticos
            for k in ["barcode", "name", "price", "cost", "stock", "minStock", "active", "unit", "presentation"] {
                assert_eq!(a.get(k), b.get(k), "{} de {} cambió", k, sku);
            }
            let want = if clean_text(b.get("category")) == "Bebidas" { "Bebidas frías" } else { "Botanas" };
            assert_eq!(clean_text(a.get("category")), want, "{}", sku);
        }
        // la misma orden otra vez no hace nada (ya estaba aplicada)
        assert_eq!(apply_command(&conn, &cmd), ("aplicado", String::new()));
        assert_eq!(count(&conn), 3);
        // la venta sigue funcionando con la categoría nueva
        dispatch("open_cash_register", &json!({"openingAmount":0}), &t, &conn, &mut s).unwrap();
        dispatch("checkout", &json!({"clientId":"S-CAT","items":[{"sku":"BEB-0001","qty":2}],"payments":{"Efectivo":24.0}}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 8.0);
    }

    #[test]
    fn catalogo_desde_el_panel_rechaza_repetidos_y_datos_viejos() {
        let (conn, mut s, t) = fresh();
        dispatch("save_catalog", &json!({"kind":"category","name":"Bebidas"}), &t, &conn, &mut s).unwrap();
        dispatch("save_catalog", &json!({"kind":"category","name":"Botanas"}), &t, &conn, &mut s).unwrap();
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        // nombre repetido (sin importar mayúsculas) al renombrar y al crear
        let why = apply_command(&conn, &cat_cmd("44444444-aaaa-4bbb-8ccc-000000000002", json!({"kind":"category","id":"bebidas","old_name":"Bebidas","name":"botanas"}))).1;
        assert!(why.contains("Ya existe"), "{}", why);
        let why = apply_command(&conn, &cat_cmd("44444444-aaaa-4bbb-8ccc-000000000003", json!({"kind":"category","name":" BEBIDAS "}))).1;
        assert!(why.contains("Ya existe"), "{}", why);
        // si el nombre cambió en la caja mientras la orden esperaba, se rechaza
        dispatch("save_catalog", &json!({"kind":"category","id":"bebidas","name":"Refrescos"}), &t, &conn, &mut s).unwrap();
        let why = apply_command(&conn, &cat_cmd("44444444-aaaa-4bbb-8ccc-000000000004", json!({"kind":"category","id":"bebidas","old_name":"Bebidas","name":"Bebidas frías"}))).1;
        assert!(why.contains("cambió"), "{}", why);
        assert!(apply_command(&conn, &cat_cmd("44444444-aaaa-4bbb-8ccc-000000000005", json!({"kind":"color","name":"Rojo"}))).1.contains("no reconocido"));
        assert!(apply_command(&conn, &cat_cmd("44444444-aaaa-4bbb-8ccc-000000000006", json!({"kind":"category","name":"  "}))).1.contains("vacío"));
        assert!(apply_command(&conn, &cat_cmd("44444444-aaaa-4bbb-8ccc-000000000007", json!({"kind":"category","id":"no-existe","name":"X"}))).1.contains("ya no existe"));
        assert_eq!(clean_text(get_item(&conn, "products", "BEB-0001").unwrap().get("category")), "Bebidas", "nada se cambió");
        assert_eq!(list_items(&conn, "categories").len(), 2);
    }

    #[test]
    fn alta_y_desactivar_catalogos_desde_el_panel() {
        let (conn, _s, _t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        let alta = cat_cmd("55555555-aaaa-4bbb-8ccc-000000000001", json!({"kind":"supplier","name":"Distribuidora Sur","phone":"555 123","notes":"Martes"}));
        assert_eq!(apply_command(&conn, &alta).0, "aplicado");
        assert_eq!(apply_command(&conn, &alta).0, "aplicado", "repetida: no crea otro");
        let sup = list_items(&conn, "suppliers");
        assert_eq!(sup.len(), 1);
        assert_eq!((clean_text(sup[0].get("id")), clean_text(sup[0].get("phone")), sup[0]["active"].clone()), ("distribuidora_sur".to_string(), "555 123".to_string(), json!(true)));
        // unidad sin abreviatura toma el nombre; y se puede desactivar
        assert_eq!(apply_command(&conn, &cat_cmd("55555555-aaaa-4bbb-8ccc-000000000002", json!({"kind":"unit","name":"Kilo"}))).0, "aplicado");
        assert_eq!(clean_text(get_item(&conn, "units", "kilo").unwrap().get("abbreviation")), "Kilo");
        assert_eq!(apply_command(&conn, &cat_cmd("55555555-aaaa-4bbb-8ccc-000000000003", json!({"kind":"unit","id":"kilo","old_name":"Kilo","name":"Kilo","active":false}))).0, "aplicado");
        assert_eq!(get_item(&conn, "units", "kilo").unwrap()["active"], json!(false));
        assert_eq!(stock_of(&conn, "BEB-0001"), 10.0);
    }

    #[test]
    fn los_catalogos_viajan_a_la_nube_y_suben_una_vez_en_cajas_viejas() {
        let (conn, mut s, t) = fresh();
        dispatch("save_catalog", &json!({"kind":"unit","name":"Pieza","abbreviation":"pz"}), &t, &conn, &mut s).unwrap();
        let (batch, _) = build_push_batch(&conn, PUSH_BATCH);
        let c = batch["catalogs"].as_array().unwrap().iter().find(|c| c["id"] == "pieza").cloned().unwrap();
        assert_eq!((c["kind"].clone(), c["name"].clone(), c["data"]["abbreviation"].clone(), c["active"].clone()), (json!("unit"), json!("Pieza"), json!("pz"), json!(true)));
        // una caja que ya habia subido todo (sin catalogos) los encola una sola vez, sin cambiarlos
        clear_outbox(&conn);
        let before = snapshot(&conn);
        outbox_enqueue_catalogs(&conn).unwrap();
        assert_eq!(before, snapshot(&conn));
        let keys = outbox_keys(&conn);
        assert!(!keys.is_empty() && keys.iter().all(|(st, _)| ["categories", "units", "suppliers", "presentations"].contains(&st.as_str())), "{:?}", keys);
        // borrar un catalogo viaja como borrado
        clear_outbox(&conn);
        dispatch("delete_catalog", &json!({"kind":"unit","id":"pieza"}), &t, &conn, &mut s).unwrap();
        let (batch, _) = build_push_batch(&conn, PUSH_BATCH);
        assert_eq!(batch["catalogs"][0]["deleted"], json!(true));
        assert_eq!(batch["catalogs"][0]["name"], json!("Pieza"));
    }

    #[test]
    fn remote_sync_tambien_entrega_catalogos() {
        let (conn, mut s, t) = fresh();
        dispatch("save_catalog", &json!({"kind":"category","name":"Bebidas"}), &t, &conn, &mut s).unwrap();
        let seq = dispatch("remote_sync", &json!({}), &t, &conn, &mut s).unwrap()["seq"].as_i64().unwrap();
        apply_command(&conn, &cat_cmd("66666666-aaaa-4bbb-8ccc-000000000001", json!({"kind":"category","id":"bebidas","old_name":"Bebidas","name":"Bebidas frías"})));
        let r = dispatch("remote_sync", &json!({"since": seq}), &t, &conn, &mut s).unwrap();
        assert_eq!(r["categories"][0]["name"], json!("Bebidas frías"));
    }

    #[test]
    fn remote_sync_entrega_productos_solo_si_hubo_cambios() {
        let (conn, mut s, t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        let r = dispatch("remote_sync", &json!({}), &t, &conn, &mut s).unwrap();
        let seq = r["seq"].as_i64().unwrap();
        let r = dispatch("remote_sync", &json!({"since": seq}), &t, &conn, &mut s).unwrap();
        assert!(r.get("products").is_none());
        apply_command(&conn, &orden("BEB-0001", json!({"price": 12.0}), json!({"price": 20.0})));
        let r = dispatch("remote_sync", &json!({"since": seq}), &t, &conn, &mut s).unwrap();
        assert_eq!(r["seq"].as_i64().unwrap(), seq + 1);
        assert_eq!(num_of(r["products"][0].get("price")), 20.0);
        assert!(dispatch("remote_sync", &json!({}), "token-falso", &conn, &mut s).is_err());
    }

    #[test]
    fn productos_nuevos_no_sobrescriben_a_los_existentes() {
        let (conn, mut s, t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        put(&conn, "BEB-0002", "", "Granel", 9.0, 7.0);
        // el SKU que mande el cliente se ignora: jamas debe pisar a un producto existente
        let r = dispatch("save_product", &json!({"record":{"sku":"BEB-0001","barcode":"222","name":"Nuevo","category":"Bebidas","price":20,"cost":10,"stock":3}}), &t, &conn, &mut s).unwrap();
        assert_ne!(r["product"]["sku"].as_str().unwrap(), "BEB-0001");
        assert_eq!(count(&conn), 3);
        assert_eq!(get_item(&conn, "products", "BEB-0001").unwrap()["name"], "Agua");
        assert_eq!(stock_of(&conn, "BEB-0001"), 10.0);
        // codigo de barras obligatorio y unico
        assert!(dispatch("save_product", &json!({"record":{"name":"X","category":"Bebidas","price":1,"cost":1}}), &t, &conn, &mut s).is_err());
        assert!(dispatch("save_product", &json!({"record":{"barcode":"111","name":"Y","category":"Bebidas","price":1,"cost":1}}), &t, &conn, &mut s).is_err());
        assert_eq!(count(&conn), 3);
        // editar conserva identificador y existencia
        dispatch("save_product", &json!({"editingSku":"BEB-0001","record":{"barcode":"111","name":"Agua 600","category":"Bebidas","price":13,"cost":5,"stock":999}}), &t, &conn, &mut s).unwrap();
        assert_eq!(get_item(&conn, "products", "BEB-0001").unwrap()["name"], "Agua 600");
        assert_eq!(stock_of(&conn, "BEB-0001"), 10.0);
        // un producto viejo sin codigo (a granel) se puede seguir editando
        dispatch("save_product", &json!({"editingSku":"BEB-0002","record":{"barcode":"","name":"Granel","category":"Bebidas","price":9,"cost":4,"active":false}}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0002"), 7.0);
        assert!(dispatch("save_product", &json!({"editingSku":"NOPE","record":{"barcode":"999","name":"Z","category":"Bebidas"}}), &t, &conn, &mut s).is_err());
        assert_eq!(count(&conn), 3);
        // 50 productos nuevos seguidos: ids distintos
        let mut ids = std::collections::HashSet::new();
        for i in 0..50 {
            let r = dispatch("save_product", &json!({"record":{"barcode":format!("B{}",i),"name":format!("P{}",i),"category":"Bebidas","price":1,"cost":1}}), &t, &conn, &mut s).unwrap();
            ids.insert(r["product"]["sku"].as_str().unwrap().to_string());
        }
        assert_eq!(ids.len(), 50);
        assert_eq!(count(&conn), 53);
    }

    #[test]
    fn un_alta_nunca_pisa_a_un_producto_que_quedo_en_edicion() {
        let (conn, mut s, t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        // la pantalla dejo "BEB-0001" en editingSku pero dice que es un alta: se crea uno nuevo
        let r = dispatch("save_product", &json!({"mode":"new","editingSku":"BEB-0001","record":{"barcode":"750100","name":"Chocolate","category":"Botanas","price":14,"cost":8,"stock":6}}), &t, &conn, &mut s).unwrap();
        assert_ne!(r["product"]["sku"], "BEB-0001");
        assert_eq!(count(&conn), 2);
        let agua = get_item(&conn, "products", "BEB-0001").unwrap();
        assert_eq!(agua["name"], "Agua");
        assert_eq!(agua["barcode"], "111");
        assert_eq!(stock_of(&conn, "BEB-0001"), 10.0);
        // una edicion que cambia nombre Y codigo a la vez pide confirmar y no toca nada
        let e = dispatch("save_product", &json!({"mode":"edit","editingSku":"BEB-0001","record":{"barcode":"999","name":"Otra cosa","category":"Bebidas","price":1,"cost":1}}), &t, &conn, &mut s);
        assert!(e.unwrap_err().starts_with("CONFIRMAR:"));
        assert_eq!(get_item(&conn, "products", "BEB-0001").unwrap()["name"], "Agua");
        // las ediciones normales (solo precio, o solo nombre) pasan sin preguntar
        dispatch("save_product", &json!({"mode":"edit","editingSku":"BEB-0001","record":{"barcode":"111","name":"Agua 1L","category":"Bebidas","price":13,"cost":6}}), &t, &conn, &mut s).unwrap();
        assert_eq!(get_item(&conn, "products", "BEB-0001").unwrap()["name"], "Agua 1L");
        assert_eq!(stock_of(&conn, "BEB-0001"), 10.0);
        // y con confirmacion explicita, el cambio grande se permite
        dispatch("save_product", &json!({"mode":"edit","editingSku":"BEB-0001","confirmRename":true,"record":{"barcode":"999","name":"Otra cosa","category":"Bebidas","price":1,"cost":1}}), &t, &conn, &mut s).unwrap();
        assert_eq!(get_item(&conn, "products", "BEB-0001").unwrap()["barcode"], "999");
        assert_eq!(stock_of(&conn, "BEB-0001"), 10.0);
    }

    #[test]
    fn la_personalizacion_conserva_todas_sus_opciones() {
        let n = normalize_settings(&json!({"ticketPaperWidth":"58","ticketCompactMode":true,"ticketLineSpacing":"tight","cashCutLineSpacing":"wide","cashCutShowUnit":true,"cashCutShowSupplier":true,"cashCutShowBarcode":false}));
        // v0.2.13: las opciones viejas pasan a la impresion unificada sin perderse
        assert_eq!(n["printPaperWidth"], "57");
        assert_eq!(n["printCompact"], true);
        assert_eq!(n["printLineSpacing"], "tight");
        assert_eq!(n["saleShowTitle"], false, "en modo compacto el ticket no llevaba titulo");
        assert_eq!(n["cutXShowBarcode"], false);
        assert_eq!(n["cutZShowProducts"], true);
        assert_eq!(n["saleTitle"], "Ticket de venta");
        assert_eq!(n["cutZTitle"], "Corte de caja · Corte Z");
        // y lo que se guarda desde la pestaña nueva se respeta
        // v0.2.26: el tema elegido se guarda; vacio si nunca se eligio o si no es uno conocido
        assert_eq!(n["theme"], "");
        assert_eq!(normalize_settings(&json!({"theme":"Farmacia"}))["theme"], "farmacia");
        assert_eq!(normalize_settings(&json!({"theme":"cafeteria"}))["theme"], "cafeteria");
        assert_eq!(normalize_settings(&json!({"theme":"<script>"}))["theme"], "");
        let m = normalize_settings(&json!({"printPaperWidth":"80","printCompact":false,"saleShowIva":false,"cutXShowIva":true,"cutZFooter":"Firma del encargado","printFontSize":9}));
        assert_eq!(m["printPaperWidth"], "80");
        assert_eq!(m["printCompact"], false);
        assert_eq!(m["saleShowIva"], false);
        assert_eq!(m["cutXShowIva"], true);
        assert_eq!(m["cutZFooter"], "Firma del encargado");
        assert_eq!(m["printFontSize"], 9.0);
        assert_eq!(n["ticketPaperWidth"], "58");
        assert_eq!(n["ticketCompactMode"], true);
        assert_eq!(n["ticketLineSpacing"], "tight");
        assert_eq!(n["cashCutLineSpacing"], "wide");
        assert_eq!(n["cashCutShowUnit"], true);
        assert_eq!(n["cashCutShowSupplier"], true);
        assert_eq!(n["cashCutShowBarcode"], false);
        let d = normalize_settings(&json!({}));
        assert_eq!(d["ticketPaperWidth"], "80");
        assert_eq!(d["cashCutShowName"], true);
    }

    #[test]
    fn venta_completa_descuenta_inventario_y_valida_el_total() {
        let (conn, mut s, t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.5, 10.0);
        put(&conn, "P1759000000000ABC", "222", "Refresco", 18.0, 5.0);
        // sin caja abierta no se puede vender
        let items = json!([{"sku":"BEB-0001","qty":2},{"sku":"P1759000000000ABC","qty":1}]);
        assert!(dispatch("checkout", &json!({"items":items,"payments":{"Efectivo":43.0}}), &t, &conn, &mut s).is_err());
        dispatch("open_cash_register", &json!({"openingAmount":100}), &t, &conn, &mut s).unwrap();
        // pago que no coincide: rechazado y sin tocar inventario
        let bad = dispatch("checkout", &json!({"clientId":"S1","items":items,"payments":{"Efectivo":44.0}}), &t, &conn, &mut s);
        assert!(bad.is_err() && bad.unwrap_err().contains("no coincide con el total"));
        assert_eq!(stock_of(&conn, "BEB-0001"), 10.0);
        assert_eq!(stock_of(&conn, "P1759000000000ABC"), 5.0);
        // pago correcto: descuenta una sola vez y registra movimientos
        dispatch("checkout", &json!({"clientId":"S2","items":items,"payments":{"Efectivo":43.0}}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 8.0);
        assert_eq!(stock_of(&conn, "P1759000000000ABC"), 4.0);
        // reintento con el mismo folio no vuelve a descontar
        dispatch("checkout", &json!({"clientId":"S2","items":items,"payments":{"Efectivo":43.0}}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 8.0);
        // cancelar la venta devuelve el inventario
        dispatch("cancel_sale", &json!({"id":"S2"}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 10.0);
        assert_eq!(stock_of(&conn, "P1759000000000ABC"), 5.0);
    }

    fn outbox_keys(conn: &Connection) -> Vec<(String, String)> {
        let mut stmt = conn.prepare("SELECT store, id FROM outbox ORDER BY store, id").unwrap();
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        rows.filter_map(|r| r.ok()).collect()
    }
    fn snapshot(conn: &Connection) -> Vec<(String, String, String)> {
        let mut stmt = conn.prepare("SELECT store, id, data FROM store_data ORDER BY store, id").unwrap();
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        rows.filter_map(|r| r.ok()).collect()
    }
    fn clear_outbox(conn: &Connection) { conn.execute("DELETE FROM outbox", []).unwrap(); }

    // ---------- rutina de diagnostico: partes sensibles (ver .claude/skills/diagnostico-antes-de-publicar) ----------

    fn login_as(conn: &Connection, s: &mut HashMap<String, Session>, username: &str, password: &str) -> String {
        let r = dispatch("login", &json!({"username": username, "password": password}), "", conn, s).unwrap();
        assert_eq!(r["ok"], true, "no pudo entrar {}: {}", username, r);
        r["sessionToken"].as_str().unwrap().to_string()
    }

    #[test]
    fn cortes_x_y_z_completos() {
        let (conn, mut s, t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        let items = json!([{"sku":"BEB-0001","qty":2}]);
        // con la caja cerrada no se cobra
        assert!(dispatch("checkout", &json!({"clientId":"S0","items":items,"payments":{"Efectivo":24.0}}), &t, &conn, &mut s).is_err());
        dispatch("open_cash_register", &json!({"openingAmount":100}), &t, &conn, &mut s).unwrap();
        // no se puede abrir dos veces
        assert!(dispatch("open_cash_register", &json!({"openingAmount":50}), &t, &conn, &mut s).is_err());
        dispatch("checkout", &json!({"clientId":"S1","items":items,"payments":{"Efectivo":24.0}}), &t, &conn, &mut s).unwrap();
        // pago mixto
        dispatch("checkout", &json!({"clientId":"S2","items":items,"payments":{"Efectivo":10.0,"Tarjeta":14.0}}), &t, &conn, &mut s).unwrap();
        // una venta cancelada no cuenta en el corte
        dispatch("checkout", &json!({"clientId":"S3","items":[{"sku":"BEB-0001","qty":1}],"payments":{"Efectivo":12.0}}), &t, &conn, &mut s).unwrap();
        dispatch("cancel_sale", &json!({"id":"S3"}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 6.0);

        let x = dispatch("cash_cut", &json!({"type":"x"}), &t, &conn, &mut s).unwrap();
        assert_eq!(x["cut"]["total"], 48.0);
        assert_eq!(x["cut"]["salesCount"], 2);
        assert_eq!(x["cut"]["payments"]["Efectivo"], 34.0);
        assert_eq!(x["cut"]["payments"]["Tarjeta"], 14.0);
        assert_eq!(x["cut"]["openingAmount"], 100.0);
        // el X no cierra la caja: se sigue cobrando
        dispatch("checkout", &json!({"clientId":"S4","items":[{"sku":"BEB-0001","qty":1}],"payments":{"Efectivo":12.0}}), &t, &conn, &mut s).unwrap();

        // el Z se niega con tickets en espera o con productos sin cobrar
        let held = dispatch("cash_cut", &json!({"type":"z","pendingHeldTickets":1}), &t, &conn, &mut s);
        assert!(held.unwrap_err().contains("en espera"));
        assert!(dispatch("cash_cut", &json!({"type":"z","pendingCartItems":2}), &t, &conn, &mut s).is_err());
        let z = dispatch("cash_cut", &json!({"type":"z"}), &t, &conn, &mut s).unwrap();
        assert_eq!(z["cut"]["total"], 60.0);
        assert_eq!(z["cut"]["salesCount"], 3);
        // despues del Z la caja queda cerrada y no se cobra
        assert!(dispatch("checkout", &json!({"clientId":"S5","items":[{"sku":"BEB-0001","qty":1}],"payments":{"Efectivo":12.0}}), &t, &conn, &mut s).is_err());
        assert!(dispatch("cash_cut", &json!({"type":"x"}), &t, &conn, &mut s).is_err());
        // y se puede abrir un turno nuevo, que empieza en cero (en la tienda pasan
        // segundos entre el Z y la apertura; aqui se espera un poco para no "empatar" el milisegundo)
        std::thread::sleep(std::time::Duration::from_millis(5));
        dispatch("open_cash_register", &json!({"openingAmount":80}), &t, &conn, &mut s).unwrap();
        let x2 = dispatch("cash_cut", &json!({"type":"x"}), &t, &conn, &mut s).unwrap();
        assert_eq!(x2["cut"]["total"], 0.0);
        assert_eq!(x2["cut"]["salesCount"], 0);
        assert_eq!(stock_of(&conn, "BEB-0001"), 5.0);
    }

    // ---------- metodo de descuento (prioridad del dueño) ----------

    // v0.2.24: la pantalla ya no recarga todo despues de cobrar; usa lo que devuelve el cobro.
    // Eso tiene que ser exactamente lo que quedo guardado.
    #[test]
    fn el_cobro_devuelve_la_existencia_y_los_movimientos_que_guardo() {
        let (conn, mut s, t) = fresh();
        put(&conn, "A1", "111", "Agua", 12.0, 10.0);
        put(&conn, "B1", "222", "Refresco", 18.0, 5.0);
        put(&conn, "C1", "333", "Pan", 9.0, 7.0);
        dispatch("open_cash_register", &json!({"openingAmount": 100}), &t, &conn, &mut s).unwrap();
        let r = dispatch("checkout", &json!({"clientId":"V1","items":[{"sku":"A1","qty":2},{"sku":"B1","qty":1},{"sku":"A1","qty":1}],"payments":{"Efectivo":54.0}}), &t, &conn, &mut s).unwrap();
        let prods = r["products"].as_array().unwrap();
        assert_eq!(prods.len(), 2, "solo los productos vendidos (lineas repetidas unidas)");
        for p in prods {
            let sku = clean_text(p.get("sku"));
            assert_eq!(num_of(p.get("stock")), stock_of(&conn, &sku), "la existencia devuelta es la guardada ({})", sku);
        }
        assert_eq!(stock_of(&conn, "A1"), 7.0);
        assert_eq!(stock_of(&conn, "B1"), 4.0);
        assert_eq!(stock_of(&conn, "C1"), 7.0, "lo que no se vendio no se toca");
        let moves = r["moves"].as_array().unwrap();
        assert_eq!(moves.len(), 2);
        for m in moves {
            let id = clean_text(m.get("id"));
            assert_eq!(get_item(&conn, "moves", &id).unwrap(), *m, "el movimiento devuelto es el guardado");
            assert_eq!(clean_text(m.get("reference")), "V1");
        }
        assert_eq!(r["sale"], get_item(&conn, "sales", "V1").unwrap());
        // reintento con el mismo folio: no descuenta y no manda cambios (la pantalla recarga)
        let again = dispatch("checkout", &json!({"clientId":"V1","items":[{"sku":"A1","qty":3}],"payments":{"Efectivo":36.0}}), &t, &conn, &mut s).unwrap();
        assert_eq!(again["duplicate"], true);
        assert!(again.get("products").is_none());
        assert_eq!(stock_of(&conn, "A1"), 7.0);
        // farmacia: devuelve los lotes que quedaron del producto vendido
        dispatch("pharmacy_set", &json!({"enabled": true}), &t, &conn, &mut s).unwrap();
        dispatch("movement", &json!({"type":"entrada_compra","sku":"C1","quantity":3,"lot":"L1","expiry":day(60),"reason":"Compra"}), &t, &conn, &mut s).unwrap();
        let r2 = dispatch("checkout", &json!({"clientId":"V2","items":[{"sku":"C1","qty":8}],"payments":{"Efectivo":72.0}}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "C1"), 2.0);
        let lots = r2["lots"].as_array().unwrap();
        assert_eq!(lots.len(), 1);
        assert_eq!(num_of(lots[0].get("qty")), lot_qty(&conn, "C1", "L1"));
        assert_eq!(lot_qty(&conn, "C1", "L1"), 2.0, "salio primero lo que no tenia lote");
        // un cobro rechazado no devuelve nada y no mueve nada
        assert!(dispatch("checkout", &json!({"clientId":"V3","items":[{"sku":"B1","qty":99}],"payments":{"Efectivo":1782.0}}), &t, &conn, &mut s).is_err());
        assert_eq!(stock_of(&conn, "B1"), 4.0);
    }

    #[test]
    fn el_cobro_descuenta_exacto_aunque_lleguen_lineas_repetidas_o_sin_existencia() {
        let (conn, mut s, t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 10.0, 10.0);
        put(&conn, "BOT-0001", "222", "Papas", 20.0, 1.0);
        dispatch("open_cash_register", &json!({"openingAmount":0}), &t, &conn, &mut s).unwrap();
        // dos lineas del mismo producto: se descuentan las dos (antes solo una)
        let r = dispatch("checkout", &json!({"clientId":"S1","items":[{"sku":"BEB-0001","qty":1},{"sku":"BEB-0001","qty":2}],"payments":{"Efectivo":30.0}}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 7.0);
        assert_eq!(r["sale"]["total"], 30.0);
        let moves: Vec<Value> = list_items(&conn, "moves").into_iter().filter(|m| clean_text(m.get("reference")) == "S1").collect();
        assert_eq!(moves.len(), 1);
        assert_eq!(moves[0]["quantity"], -3.0);
        // v0.2.18: sin existencia suficiente NO se vende y no queda nada a medias
        let e2 = dispatch("checkout", &json!({"clientId":"S2","items":[{"sku":"BEB-0001","qty":1},{"sku":"BOT-0001","qty":3}],"payments":{"Efectivo":70.0}}), &t, &conn, &mut s).unwrap_err();
        assert!(e2.starts_with("SIN_EXISTENCIA:"), "{}", e2);
        assert!(e2.contains("Papas"), "{}", e2);
        assert_eq!(stock_of(&conn, "BOT-0001"), 1.0);
        assert_eq!(stock_of(&conn, "BEB-0001"), 7.0, "el otro producto del ticket tampoco se descuenta");
        assert!(get_item(&conn, "sales", "S2").is_none());
        // dos lineas que juntas pasan la existencia tambien se rechazan
        assert!(dispatch("checkout", &json!({"clientId":"S2b","items":[{"sku":"BOT-0001","qty":1},{"sku":"BOT-0001","qty":1}],"payments":{"Efectivo":40.0}}), &t, &conn, &mut s).unwrap_err().starts_with("SIN_EXISTENCIA:"));
        // justo lo que hay si se vende y queda en 0
        dispatch("checkout", &json!({"clientId":"S2c","items":[{"sku":"BOT-0001","qty":1}],"payments":{"Efectivo":20.0}}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BOT-0001"), 0.0);
        // en 0 ya no se vende
        assert!(dispatch("checkout", &json!({"clientId":"S2d","items":[{"sku":"BOT-0001","qty":1}],"payments":{"Efectivo":20.0}}), &t, &conn, &mut s).unwrap_err().starts_with("SIN_EXISTENCIA:"));
        assert_eq!(stock_of(&conn, "BOT-0001"), 0.0);
        // un pago que no cuadra no toca nada
        assert!(dispatch("checkout", &json!({"clientId":"S3","items":[{"sku":"BEB-0001","qty":1}],"payments":{"Efectivo":1.0}}), &t, &conn, &mut s).is_err());
        assert_eq!(stock_of(&conn, "BEB-0001"), 7.0);
        assert!(get_item(&conn, "sales", "S3").is_none());
        // un producto que no existe no deja nada a medias
        assert!(dispatch("checkout", &json!({"clientId":"S4","items":[{"sku":"BEB-0001","qty":1},{"sku":"NO-EXISTE","qty":1}],"payments":{"Efectivo":10.0}}), &t, &conn, &mut s).is_err());
        assert_eq!(stock_of(&conn, "BEB-0001"), 7.0);
        assert!(get_item(&conn, "sales", "S4").is_none());
        // cancelar devuelve exacto
        dispatch("cancel_sale", &json!({"id":"S1"}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 10.0);
    }

    // v0.2.18: el inventario nunca baja de 0 por salidas, mermas ni al borrar un movimiento;
    // altas con existencia y productos eliminados dejan su movimiento (quien y cuanto).
    #[test]
    fn el_inventario_no_baja_de_cero_y_altas_y_bajas_dejan_movimiento() {
        let (conn, mut s, t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 10.0, 3.0);
        let movs_of = |conn: &Connection, sku: &str, ty: &str| -> Vec<Value> {
            list_items(conn, "moves").into_iter().filter(|m| clean_text(m.get("sku")) == sku && clean_text(m.get("type")) == ty).collect()
        };
        // salida o merma mayor a lo que hay: se rechaza y no deja movimiento
        let e = dispatch("movement", &json!({"sku":"BEB-0001","type":"merma","quantity":4,"reason":"Caducado"}), &t, &conn, &mut s).unwrap_err();
        assert!(e.contains("existencia"), "{}", e);
        assert_eq!(stock_of(&conn, "BEB-0001"), 3.0);
        assert!(movs_of(&conn, "BEB-0001", "merma").is_empty());
        dispatch("movement", &json!({"sku":"BEB-0001","type":"salida_manual","quantity":3,"reason":"Consumo interno"}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 0.0);
        // entrada de 5 y luego borrar esa entrada despues de vender 4: dejaria -4, se rechaza
        let m = dispatch("movement", &json!({"sku":"BEB-0001","type":"entrada_compra","quantity":5}), &t, &conn, &mut s).unwrap();
        let entrada_id = clean_text(m["movement"].get("id"));
        dispatch("open_cash_register", &json!({"openingAmount":0}), &t, &conn, &mut s).unwrap();
        dispatch("checkout", &json!({"clientId":"V1","items":[{"sku":"BEB-0001","qty":4}],"payments":{"Efectivo":40.0}}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 1.0);
        assert!(dispatch("delete_movement", &json!({"id": entrada_id}), &t, &conn, &mut s).unwrap_err().contains("existencia"));
        assert_eq!(stock_of(&conn, "BEB-0001"), 1.0);
        assert!(get_item(&conn, "moves", &entrada_id).is_some());
        // un cajero no registra entradas solo; con el PIN de un encargado/administrador si
        dispatch("save_user", &json!({"username":"5678","password":"5678","role":"cajero"}), &t, &conn, &mut s).unwrap();
        let tc = login_as(&conn, &mut s, "5678", "5678");
        assert!(dispatch("movement", &json!({"sku":"BEB-0001","type":"entrada_compra","quantity":2}), &tc, &conn, &mut s).is_err());
        assert!(dispatch("movement", &json!({"sku":"BEB-0001","type":"entrada_compra","quantity":2,"admin":{"code":"9999"}}), &tc, &conn, &mut s).is_err());
        let ok = dispatch("movement", &json!({"sku":"BEB-0001","type":"entrada_compra","quantity":2,"admin":{"code":"1234"}}), &tc, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 3.0);
        assert_eq!(clean_text(ok["movement"].get("authorizedBy")), "Admin");
        // con la autorizacion el cajero NO puede sacar mercancia (solo entradas)
        assert!(dispatch("movement", &json!({"sku":"BEB-0001","type":"merma","quantity":1,"admin":{"code":"1234"}}), &tc, &conn, &mut s).is_err());
        assert_eq!(stock_of(&conn, "BEB-0001"), 3.0);
        // alta con existencia inicial: deja movimiento "alta_producto" con la cantidad
        let a = dispatch("save_product", &json!({"mode":"new","record":{"barcode":"333","name":"Jugo","category":"Bebidas","price":15,"cost":8,"stock":6}}), &t, &conn, &mut s).unwrap();
        let jugo = clean_text(a["product"].get("sku"));
        let altas = movs_of(&conn, &jugo, "alta_producto");
        assert_eq!(altas.len(), 1);
        assert_eq!((num_of(altas[0].get("quantity")), num_of(altas[0].get("stockBefore")), num_of(altas[0].get("stockAfter"))), (6.0, 0.0, 6.0));
        assert_eq!(clean_text(altas[0].get("user")), "Admin");
        // v0.2.19: el alta en 0 tambien queda registrada (quien agrego el producto)
        let b = dispatch("save_product", &json!({"mode":"new","record":{"barcode":"444","name":"Galletas","category":"Bebidas","price":15,"cost":8,"stock":0}}), &t, &conn, &mut s).unwrap();
        let alta0 = movs_of(&conn, &clean_text(b["product"].get("sku")), "alta_producto");
        assert_eq!(alta0.len(), 1);
        assert_eq!(num_of(alta0[0].get("quantity")), 0.0);
        // editar no cambia la existencia (y su registro es "edicion_producto", no un alta)
        dispatch("save_product", &json!({"mode":"edit","editingSku":jugo,"record":{"barcode":"333","name":"Jugo","category":"Bebidas","price":16,"cost":8,"stock":99}}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, &jugo), 6.0);
        assert_eq!(movs_of(&conn, &jugo, "alta_producto").len(), 1);
        // eliminar: deja movimiento "baja_producto" con lo que tenia y quien lo hizo
        dispatch("delete_product", &json!({"sku": jugo}), &t, &conn, &mut s).unwrap();
        assert!(get_item(&conn, "products", &jugo).is_none());
        let bajas = movs_of(&conn, &jugo, "baja_producto");
        assert_eq!(bajas.len(), 1);
        assert_eq!((num_of(bajas[0].get("quantity")), num_of(bajas[0].get("stockBefore")), num_of(bajas[0].get("stockAfter"))), (-6.0, 6.0, 0.0));
        assert_eq!(clean_text(bajas[0].get("productName")), "Jugo");
        assert_eq!(clean_text(bajas[0].get("user")), "Admin");
        // los demas productos intactos
        assert_eq!(stock_of(&conn, "BEB-0001"), 3.0);
    }

    // v0.2.22 (DELFOS): el bote de basura de Movimientos borraba CUALQUIER movimiento. Borrar
    // el de una venta regresaba la existencia con la venta cobrada, y borrar un "movimiento
    // eliminado" volvia a aplicar el original. Ahora solo entradas, salidas y mermas de la caja.
    #[test]
    fn solo_se_borran_entradas_salidas_y_mermas_hechas_en_la_caja() {
        let (conn, mut s, t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 10.0, 10.0);
        let moves_of = |conn: &Connection, ty: &str| -> Vec<Value> {
            list_items(conn, "moves").into_iter().filter(|m| clean_text(m.get("sku")) == "BEB-0001" && clean_text(m.get("type")) == ty).collect()
        };
        // una venta de 3: su movimiento NO se borra, la existencia y la venta no cambian
        dispatch("open_cash_register", &json!({"openingAmount":0}), &t, &conn, &mut s).unwrap();
        dispatch("checkout", &json!({"clientId":"V1","items":[{"sku":"BEB-0001","qty":3}],"payments":{"Efectivo":30.0}}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 7.0);
        let venta_id = clean_text(moves_of(&conn, "venta")[0].get("id"));
        let e = dispatch("delete_movement", &json!({"id": venta_id}), &t, &conn, &mut s).unwrap_err();
        assert!(e.contains("cancela la venta"), "{}", e);
        assert_eq!(stock_of(&conn, "BEB-0001"), 7.0, "borrar la venta no regresa existencia");
        assert!(get_item(&conn, "moves", &venta_id).is_some());
        assert!(moves_of(&conn, "eliminacion_movimiento").is_empty());
        // la forma correcta sigue funcionando: cancelar la venta devuelve una sola vez
        dispatch("cancel_sale", &json!({"id":"V1"}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 10.0);
        // la devolucion de una cancelacion tampoco se borra (volveria a descontar)
        let dev_id = clean_text(moves_of(&conn, "devolucion_venta")[0].get("id"));
        assert!(dispatch("delete_movement", &json!({"id": dev_id}), &t, &conn, &mut s).is_err());
        assert_eq!(stock_of(&conn, "BEB-0001"), 10.0);
        // entrada de 5 equivocada: se borra y la existencia regresa exacto
        let m = dispatch("movement", &json!({"sku":"BEB-0001","type":"entrada_compra","quantity":5}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 15.0);
        dispatch("delete_movement", &json!({"id": clean_text(m["movement"].get("id"))}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 10.0);
        // salida y merma equivocadas: se borran y la mercancia regresa
        let sa = dispatch("movement", &json!({"sku":"BEB-0001","type":"salida_manual","quantity":2,"reason":"error"}), &t, &conn, &mut s).unwrap();
        let me = dispatch("movement", &json!({"sku":"BEB-0001","type":"merma","quantity":1,"reason":"Caducado"}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 7.0);
        dispatch("delete_movement", &json!({"id": clean_text(sa["movement"].get("id"))}), &t, &conn, &mut s).unwrap();
        dispatch("delete_movement", &json!({"id": clean_text(me["movement"].get("id"))}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 10.0);
        // el registro "movimiento eliminado" no se borra (volveria a aplicar el original)
        let del = moves_of(&conn, "eliminacion_movimiento");
        assert_eq!(del.len(), 3);
        for d in &del {
            assert!(dispatch("delete_movement", &json!({"id": clean_text(d.get("id"))}), &t, &conn, &mut s).is_err());
        }
        assert_eq!(stock_of(&conn, "BEB-0001"), 10.0);
        // un conteo fisico tampoco se borra
        dispatch("count", &json!({"sku":"BEB-0001","countedStock":8}), &t, &conn, &mut s).unwrap();
        let cnt = clean_text(moves_of(&conn, "ajuste_conteo")[0].get("id"));
        assert!(dispatch("delete_movement", &json!({"id": cnt}), &t, &conn, &mut s).is_err());
        assert_eq!(stock_of(&conn, "BEB-0001"), 8.0);
        // lo hecho desde el panel se deshace en el panel, no en la caja
        assert_eq!(apply_command(&conn, &mov("22222222-aaaa-4bbb-8ccc-000000000001", "BEB-0001", "merma", 2.0)).0, "aplicado");
        assert_eq!(stock_of(&conn, "BEB-0001"), 6.0);
        let e = dispatch("delete_movement", &json!({"id": "MOV-PANEL-22222222-aaaa-4bbb-8ccc-000000000001"}), &t, &conn, &mut s).unwrap_err();
        assert!(e.contains("panel"), "{}", e);
        assert_eq!(stock_of(&conn, "BEB-0001"), 6.0);
        // una cantidad tecleada con el codigo de barras se rechaza (caso del 12 de sep.)
        for q in [7622210267856.0_f64, 75010553.0] {
            assert!(dispatch("movement", &json!({"sku":"BEB-0001","type":"entrada_compra","quantity":q}), &t, &conn, &mut s).is_err());
            assert_eq!(apply_command(&conn, &json!({"id":"33333333-aaaa-4bbb-8ccc-000000000001","type":"stock_move","payload":{"internal_id":"BEB-0001","type":"entrada_compra","quantity":q,"reason":"x"}})).0, "rechazado");
        }
        assert_eq!(stock_of(&conn, "BEB-0001"), 6.0);
    }

    // v0.2.22: prueba de punta a punta del metodo de descuento. Cientos de operaciones al azar
    // (ventas, entradas, salidas, mermas, conteos, cancelaciones, ventas y ordenes del panel repetidas,
    // borrados permitidos y prohibidos) y despues de CADA una se comprueba que:
    //  - la existencia de cada producto = inicial + suma de sus movimientos (sin contar los
    //    registros de "movimiento eliminado", porque el original ya no esta);
    //  - cada venta tiene sus movimientos de venta que descuentan exacto lo vendido, y cada
    //    venta cancelada devolvio exacto una sola vez;
    //  - nunca hay existencia negativa.
    #[test]
    fn la_existencia_siempre_cuadra_con_ventas_y_movimientos() {
        for seed in [7u64, 2026, 1812] {
            let (conn, mut s, t) = fresh();
            let skus = ["A1", "A2", "A3"];
            let initial = [5.0, 0.0, 12.0];
            for (i, sku) in skus.iter().enumerate() { put(&conn, sku, &format!("75000{}", i), sku, 10.0, initial[i]); }
            dispatch("open_cash_register", &json!({"openingAmount":0}), &t, &conn, &mut s).unwrap();
            let mut rng = seed;
            let mut next = |n: u64| -> u64 { rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); (rng >> 33) % n };
            let mut sales: Vec<String> = vec![];
            let mut cmd_ids: Vec<String> = vec![];
            for step in 0..250 {
                let sku = skus[next(3) as usize];
                let q = (next(6) + 1) as f64;
                match next(11) {
                    0 | 1 | 2 => {
                        let id = format!("S{}-{}", seed, step);
                        let other = skus[next(3) as usize];
                        let items = json!([{"sku":sku,"qty":q},{"sku":other,"qty":1}]);
                        let total = (q + 1.0) * 10.0;
                        if dispatch("checkout", &json!({"clientId":id,"items":items,"payments":{"Efectivo":total}}), &t, &conn, &mut s).is_ok() {
                            sales.push(id.clone());
                            // el mismo folio otra vez (reintento) no descuenta dos veces
                            let _ = dispatch("checkout", &json!({"clientId":id,"items":items,"payments":{"Efectivo":total}}), &t, &conn, &mut s);
                        }
                    }
                    3 => { let _ = dispatch("movement", &json!({"sku":sku,"type":"entrada_compra","quantity":q}), &t, &conn, &mut s); }
                    4 => { let ty = if next(2) == 0 { "salida_manual" } else { "merma" }; let _ = dispatch("movement", &json!({"sku":sku,"type":ty,"quantity":q,"reason":"prueba"}), &t, &conn, &mut s); }
                    5 => {
                        // orden del panel; a veces llega repetida (se reintento el envio)
                        let cid = if !cmd_ids.is_empty() && next(3) == 0 { cmd_ids[next(cmd_ids.len() as u64) as usize].clone() } else { format!("{:08x}-aaaa-4bbb-8ccc-{:012x}", seed, step) };
                        let ty = ["entrada_compra", "salida_manual", "merma"][next(3) as usize];
                        let _ = apply_command(&conn, &json!({"id":cid,"type":"stock_move","payload":{"internal_id":sku,"type":ty,"quantity":q,"reason":"panel"}}));
                        cmd_ids.push(cid);
                    }
                    6 => { if !sales.is_empty() { let id = sales[next(sales.len() as u64) as usize].clone(); let _ = dispatch("cancel_sale", &json!({"id":id}), &t, &conn, &mut s); } }
                    7 => { let _ = dispatch("count", &json!({"sku":sku,"countedStock":next(15) as f64}), &t, &conn, &mut s); }
                    8 => {
                        // venta cobrada desde el panel (celular); a veces la orden llega repetida
                        let cid = format!("{:08x}-bbbb-4bbb-8ccc-{:012x}", seed, step);
                        let cmd = json!({"id":cid,"type":"sale_create","payload":{"items":[{"sku":sku,"qty":q}],"paymentMethod":"Efectivo","by":"dueno@correo.com"}});
                        if apply_command(&conn, &cmd).0 == "aplicado" {
                            sales.push(format!("SALE-PANEL-{}", cid));
                            if next(2) == 0 { let _ = apply_command(&conn, &cmd); }
                        }
                    }
                    _ => {
                        // borrar un movimiento cualquiera: solo debe pasar con entradas, salidas y mermas de la caja
                        let all = list_items(&conn, "moves");
                        if !all.is_empty() {
                            let m = all[next(all.len() as u64) as usize].clone();
                            let ty = clean_text(m.get("type"));
                            let id = clean_text(m.get("id"));
                            let before = stock_of(&conn, &clean_text(m.get("sku")));
                            let r = dispatch("delete_movement", &json!({"id": id}), &t, &conn, &mut s);
                            let allowed = DELETABLE_MOVE_TYPES.contains(&ty.as_str()) && !id.starts_with("MOV-PANEL-");
                            if !allowed {
                                assert!(r.is_err(), "semilla {} paso {}: se dejo borrar un movimiento de tipo {}", seed, step, ty);
                                assert_eq!(stock_of(&conn, &clean_text(m.get("sku"))), before);
                            }
                        }
                    }
                }
                // --- comprobaciones despues de cada paso ---
                let moves = list_items(&conn, "moves");
                for (i, sku) in skus.iter().enumerate() {
                    let sum: f64 = moves.iter()
                        .filter(|m| clean_text(m.get("sku")) == *sku && clean_text(m.get("type")) != "eliminacion_movimiento")
                        .map(|m| num_of(m.get("quantity"))).sum();
                    let st = stock_of(&conn, sku);
                    assert!((st - (initial[i] + sum)).abs() < 1e-9, "semilla {} paso {}: {} tiene {} y sus movimientos dan {}", seed, step, sku, st, initial[i] + sum);
                    assert!(st >= -1e-9, "semilla {} paso {}: {} quedo en negativo ({})", seed, step, sku, st);
                }
                for sale in list_items(&conn, "sales") {
                    let sid = clean_text(sale.get("id"));
                    let cancelled = truthy_opt(sale.get("cancelled"));
                    let lines: Vec<Value> = serde_json::from_str(&clean_text(sale.get("itemsJson"))).unwrap_or_default();
                    assert!(!lines.is_empty(), "semilla {} paso {}: la venta {} no tiene lineas", seed, step, sid);
                    for sku in skus.iter() {
                        let sold: f64 = lines.iter().filter(|l| clean_text(l.get("sku")) == *sku).map(|l| num_of(l.get("qty"))).sum();
                        let ventas: f64 = moves.iter().filter(|m| clean_text(m.get("reference")) == sid && clean_text(m.get("type")) == "venta" && clean_text(m.get("sku")) == *sku)
                            .map(|m| num_of(m.get("quantity"))).sum();
                        let devs: f64 = moves.iter().filter(|m| clean_text(m.get("reference")) == sid && clean_text(m.get("type")) == "devolucion_venta" && clean_text(m.get("sku")) == *sku)
                            .map(|m| num_of(m.get("quantity"))).sum();
                        assert!((ventas + sold).abs() < 1e-9, "semilla {} paso {}: la venta {} vendio {} de {} y descontó {}", seed, step, sid, sold, sku, -ventas);
                        let expected_dev = if cancelled { sold } else { 0.0 };
                        assert!((devs - expected_dev).abs() < 1e-9, "semilla {} paso {}: la venta {} devolvio {} de {} (esperado {})", seed, step, sid, devs, sku, expected_dev);
                    }
                }
            }
            assert!(!sales.is_empty(), "semilla {}: la prueba debe cobrar ventas", seed);
        }
    }

    // v0.2.19: cada cambio a un producto (en la caja o desde el panel) queda en Movimientos
    // con quien lo hizo y que cambio; las salidas y mermas piden motivo.
    #[test]
    fn cada_cambio_de_producto_queda_registrado_con_quien_lo_hizo() {
        let (conn, mut s, t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 10.0, 5.0);
        dispatch("save_catalog", &json!({"kind":"category","name":"Bebidas"}), &t, &conn, &mut s).unwrap();
        let movs_of = |conn: &Connection, ty: &str| -> Vec<Value> {
            list_items(conn, "moves").into_iter().filter(|m| clean_text(m.get("type")) == ty).collect()
        };
        let rec = |price: f64, name: &str, active: bool| json!({"mode":"edit","editingSku":"BEB-0001","record":{"barcode":"111","name":name,"category":"Bebidas","presentation":"Pieza","unit":"pieza","price":price,"cost":5.0,"minStock":1,"active":active}});
        // editar en la caja: precio y nombre
        dispatch("save_product", &rec(12.0, "Agua 1 L", true), &t, &conn, &mut s).unwrap();
        let e = movs_of(&conn, "edicion_producto");
        assert_eq!(e.len(), 1);
        assert_eq!(clean_text(e[0].get("user")), "Admin");
        assert_eq!((num_of(e[0].get("quantity")), num_of(e[0].get("stockBefore")), num_of(e[0].get("stockAfter"))), (0.0, 5.0, 5.0));
        let notes = clean_text(e[0].get("notes"));
        assert!(notes.contains("Precio") && notes.contains("12") && notes.contains("Nombre") && notes.contains("Agua 1 L"), "{}", notes);
        // guardar sin cambiar nada no registra nada
        dispatch("save_product", &rec(12.0, "Agua 1 L", true), &t, &conn, &mut s).unwrap();
        assert_eq!(movs_of(&conn, "edicion_producto").len(), 1);
        // desactivar y activar en la caja
        dispatch("save_product", &rec(12.0, "Agua 1 L", false), &t, &conn, &mut s).unwrap();
        assert_eq!(movs_of(&conn, "producto_desactivado").len(), 1);
        dispatch("save_product", &rec(12.0, "Agua 1 L", true), &t, &conn, &mut s).unwrap();
        assert_eq!(movs_of(&conn, "producto_activado").len(), 1);
        assert_eq!(movs_of(&conn, "edicion_producto").len(), 1, "activar no cuenta como edicion de datos");
        // desde el panel: la caja anota el correo de quien lo pidio
        let by = "dueno@correo.com";
        assert_eq!(apply_command(&conn, &json!({"id":"88888888-aaaa-4bbb-8ccc-000000000001","type":"product_edit","payload":{"internal_id":"BEB-0001","before":{"cost":5.0},"after":{"cost":6.0},"by":by}})).0, "aplicado");
        let pe: Vec<Value> = movs_of(&conn, "edicion_producto").into_iter().filter(|m| clean_text(m.get("user")) == format!("Panel: {}", by)).collect();
        assert_eq!(pe.len(), 1);
        assert!(clean_text(pe[0].get("notes")).contains("Costo"), "{}", clean_text(pe[0].get("notes")));
        assert_eq!(apply_command(&conn, &json!({"id":"88888888-aaaa-4bbb-8ccc-000000000002","type":"product_active","payload":{"internal_id":"BEB-0001","active":false,"by":by}})).0, "aplicado");
        assert!(movs_of(&conn, "producto_desactivado").iter().any(|m| clean_text(m.get("user")) == format!("Panel: {}", by)));
        assert_eq!(apply_command(&conn, &json!({"id":"88888888-aaaa-4bbb-8ccc-000000000003","type":"product_create","payload":{"barcode":"999","name":"Papas","category":"Bebidas","cost":5.0,"price":9.0,"min_stock":1,"by":by}})).0, "aplicado");
        let pa: Vec<Value> = movs_of(&conn, "alta_producto").into_iter().filter(|m| clean_text(m.get("user")) == format!("Panel: {}", by)).collect();
        assert_eq!(pa.len(), 1);
        assert_eq!(num_of(pa[0].get("quantity")), 0.0);
        // una orden repetida no registra dos veces
        apply_command(&conn, &json!({"id":"88888888-aaaa-4bbb-8ccc-000000000003","type":"product_create","payload":{"barcode":"999","name":"Papas","category":"Bebidas","cost":5.0,"price":9.0,"min_stock":1,"by":by}}));
        assert_eq!(movs_of(&conn, "alta_producto").len(), 1);
        // salidas y mermas piden motivo; la existencia nunca cambio por editar
        assert_eq!(stock_of(&conn, "BEB-0001"), 5.0);
        assert!(dispatch("movement", &json!({"sku":"BEB-0001","type":"merma","quantity":1}), &t, &conn, &mut s).unwrap_err().contains("motivo"));
        assert_eq!(stock_of(&conn, "BEB-0001"), 5.0);
        let m = dispatch("movement", &json!({"sku":"BEB-0001","type":"merma","quantity":1,"reason":"Caducado"}), &t, &conn, &mut s).unwrap();
        assert_eq!(clean_text(m["movement"].get("reason")), "Caducado");
        assert_eq!(stock_of(&conn, "BEB-0001"), 4.0);
        // las entradas no piden motivo
        dispatch("movement", &json!({"sku":"BEB-0001","type":"entrada_compra","quantity":1}), &t, &conn, &mut s).unwrap();
    }

    #[test]
    fn al_abrir_carga_pocos_dias_y_el_historial_encuentra_lo_anterior() {
        let (conn, mut s, t) = fresh();
        let old = (Utc::now() - chrono::Duration::days(60)).to_rfc3339_opts(SecondsFormat::Millis, true);
        let recent = (Utc::now() - chrono::Duration::days(3)).to_rfc3339_opts(SecondsFormat::Millis, true);
        for (id, ts) in [("S-VIEJA", &old), ("S-RECIENTE", &recent)] {
            create_item(&conn, "sales", id, &json!({"id": id, "timestamp": ts, "itemsJson": "[]", "total": 5, "paymentMethod": "Efectivo"})).unwrap();
            create_item(&conn, "moves", &format!("M-{}", id), &json!({"id": format!("M-{}", id), "timestamp": ts, "type": "entrada_compra", "sku": "X", "quantity": 1})).unwrap();
        }
        let d = dispatch("data", &json!({}), &t, &conn, &mut s).unwrap();
        let ids: Vec<String> = d["sales"].as_array().unwrap().iter().map(|x| clean_text(x.get("id"))).collect();
        assert_eq!(ids, vec!["S-RECIENTE".to_string()]);
        assert_eq!(d["moves"].as_array().unwrap().len(), 1);
        // nada se borro: el historial por fechas encuentra la venta de hace 60 dias
        let from = (Utc::now() - chrono::Duration::days(90)).to_rfc3339_opts(SecondsFormat::Millis, true);
        let h = dispatch("history", &json!({"kind":"sales","from":from,"to":""}), &t, &conn, &mut s).unwrap();
        assert_eq!(h["rows"].as_array().unwrap().len(), 2);
        assert_eq!(h["rows"][0]["id"], "S-RECIENTE");
        let hm = dispatch("history", &json!({"kind":"moves","from":from,"to":recent}), &t, &conn, &mut s).unwrap();
        assert_eq!(hm["rows"].as_array().unwrap().len(), 1);
        assert!(get_item(&conn, "sales", "S-VIEJA").is_some());
    }

    #[test]
    fn el_diagnostico_encuentra_duplicados_negativos_y_ventas_sin_descuento() {
        let (conn, mut s, t) = fresh();
        put(&conn, "A", "0750100", "Galleta A", 10.0, 3.0);
        put(&conn, "B", "750100", "Galleta B", 10.0, -2.0);
        put(&conn, "C", "333", "Jugo", 10.0, 5.0);
        dispatch("open_cash_register", &json!({"openingAmount":0}), &t, &conn, &mut s).unwrap();
        dispatch("checkout", &json!({"clientId":"S-BIEN","items":[{"sku":"C","qty":1}],"payments":{"Efectivo":10.0}}), &t, &conn, &mut s).unwrap();
        // una venta guardada sin su movimiento (como las que "no se descontaron")
        create_item(&conn, "sales", "S-MAL", &json!({"id":"S-MAL","timestamp":now_iso(),"itemsJson":"[{\"sku\":\"C\",\"qty\":2,\"name\":\"Jugo\"}]","total":20})).unwrap();
        let before = snapshot(&conn);
        let d = dispatch("inventory_diagnostics", &json!({}), &t, &conn, &mut s).unwrap();
        assert_eq!(d["duplicates"].as_array().unwrap().len(), 1, "0750100 y 750100 son el mismo codigo");
        assert_eq!(d["negative"][0]["sku"], "B");
        let missing = d["missingMoves"].as_array().unwrap();
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0]["saleId"], "S-MAL");
        // el diagnostico no corrige nada solo
        assert_eq!(before, snapshot(&conn));
        // y un alta con un codigo que solo difiere en ceros se rechaza
        assert!(dispatch("save_product", &json!({"mode":"new","record":{"barcode":"00333","name":"Otro","category":"Bebidas","price":1,"cost":1}}), &t, &conn, &mut s).is_err());
    }

    #[test]
    fn cancelar_dos_veces_no_devuelve_inventario_doble() {
        let (conn, mut s, t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        dispatch("open_cash_register", &json!({"openingAmount":0}), &t, &conn, &mut s).unwrap();
        dispatch("checkout", &json!({"clientId":"S1","items":[{"sku":"BEB-0001","qty":3}],"payments":{"Efectivo":36.0}}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 7.0);
        dispatch("cancel_sale", &json!({"id":"S1"}), &t, &conn, &mut s).unwrap();
        assert!(dispatch("cancel_sale", &json!({"id":"S1"}), &t, &conn, &mut s).is_err());
        assert_eq!(stock_of(&conn, "BEB-0001"), 10.0);
    }

    #[test]
    fn un_cajero_cobra_y_corta_pero_no_edita_productos_ni_inventario() {
        let (conn, mut s, t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        dispatch("save_user", &json!({"username":"2001","password":"5678","displayName":"Ana","role":"cajero"}), &t, &conn, &mut s).unwrap();
        let c = login_as(&conn, &mut s, "2001", "5678");
        dispatch("open_cash_register", &json!({"openingAmount":100}), &c, &conn, &mut s).unwrap();
        dispatch("checkout", &json!({"clientId":"S1","items":[{"sku":"BEB-0001","qty":1}],"payments":{"Efectivo":12.0}}), &c, &conn, &mut s).unwrap();
        dispatch("cash_cut", &json!({"type":"x"}), &c, &conn, &mut s).unwrap();
        assert!(dispatch("save_product", &json!({"mode":"new","record":{"barcode":"222","name":"X","category":"Bebidas","price":1,"cost":1}}), &c, &conn, &mut s).is_err());
        assert!(dispatch("save_product", &json!({"mode":"edit","editingSku":"BEB-0001","record":{"barcode":"111","name":"Agua","category":"Bebidas","price":1,"cost":1}}), &c, &conn, &mut s).is_err());
        assert!(dispatch("movement", &json!({"sku":"BEB-0001","type":"entrada_compra","quantity":50}), &c, &conn, &mut s).is_err());
        assert!(dispatch("count", &json!({"sku":"BEB-0001","countedStock":99}), &c, &conn, &mut s).is_err());
        assert_eq!(get_item(&conn, "products", "BEB-0001").unwrap()["price"], 12.0);
        assert_eq!(stock_of(&conn, "BEB-0001"), 9.0);
        dispatch("cash_cut", &json!({"type":"z"}), &c, &conn, &mut s).unwrap();
    }

    // Base de datos "como la dejo" una version vieja: solo la tabla store_data, sin outbox.
    fn old_db(rows: &[(&str, &str, Value)]) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute("CREATE TABLE store_data (store TEXT NOT NULL, id TEXT NOT NULL, data TEXT NOT NULL, PRIMARY KEY (store, id))", []).unwrap();
        for (store, id, data) in rows {
            conn.execute("INSERT INTO store_data (store, id, data) VALUES (?1, ?2, ?3)", params![store, id, data.to_string()]).unwrap();
        }
        conn
    }
    fn old_user(username: &str, password: &str, role: &str) -> Value {
        let salt = format!("salvieja{}", username);
        json!({"username":username,"displayName":format!("Usuario {}", username),"passwordHash":hash_password(password, &salt),"salt":salt,"role":role,"pin":"","active":true,"createdAt":"2026-01-01T00:00:00.000Z","lastLogin":""})
    }
    fn old_product(sku: &str, barcode: &str, name: &str, category: &str, price: f64, stock: f64) -> Value {
        let (ci, cw) = iva_parts(price / 2.0);
        let (pi, pw) = iva_parts(price);
        json!({"sku":sku,"barcode":barcode,"name":name,"category":category,"presentation":"Pieza","supplier":"","unit":"pieza","cost":price/2.0,"price":price,"costIva":ci,"priceIva":pi,"costWithoutIva":cw,"priceWithoutIva":pw,"stock":stock,"minStock":2,"description":"","active":true})
    }
    // Productos que no se vendieron ni se tocaron deben quedar exactamente igual.
    fn untouched(before: &[(String, String, String)], conn: &Connection, skus: &[&str]) {
        for sku in skus {
            let old = before.iter().find(|(st, id, _)| st == "products" && id == sku).map(|(_, _, d)| d.clone()).unwrap();
            let now = get_item(conn, "products", sku).unwrap().to_string();
            let old_v: Value = serde_json::from_str(&old).unwrap();
            assert_eq!(old_v.to_string(), now, "el producto {} cambio", sku);
        }
    }

    #[test]
    fn la_version_nueva_abre_una_base_de_la_v0_1_2_sin_perder_nada() {
        // v0.1.2: sin caja (ni apertura ni cortes), sin permisos por rol, ventas sin desglose de pago
        let conn = old_db(&[
            ("users", "1234", old_user("1234", "1234", "admin")),
            ("products", "BEB-0001", old_product("BEB-0001", "7501", "Agua", "Bebidas", 12.0, 10.0)),
            ("products", "ABA-0001", old_product("ABA-0001", "", "Frijol granel", "Abarrotes", 9.0, 20.0)),
            ("products", "BOT-0001", old_product("BOT-0001", "7502", "Papas", "Botanas", 18.0, 5.0)),
            ("sales", "SALE-1700000000000", json!({"id":"SALE-1700000000000","timestamp":"2026-01-10T10:00:00.000Z","itemsJson":"[{\"sku\":\"BEB-0001\",\"qty\":1}]","subtotal":12,"discount":0,"total":12,"paymentMethod":"Efectivo","user":"Usuario 1234","notes":"","profit":6})),
            ("moves", "MOV-1700000000000-BEB-0001", json!({"id":"MOV-1700000000000-BEB-0001","timestamp":"2026-01-10T10:00:00.000Z","type":"venta","sku":"BEB-0001","productName":"Agua","quantity":-1,"stockBefore":11,"stockAfter":10,"unitCost":6,"totalCost":-6,"reason":"Venta POS","reference":"SALE-1700000000000","user":"Usuario 1234","notes":""})),
            ("settings", "app", json!({"key":"app","value":"{\"storeTitle\":\"Abarrotes Viejo\"}"})),
        ]);
        let before = snapshot(&conn);
        init_db(&conn);
        assert_eq!(before, snapshot(&conn), "abrir con la version nueva no debe cambiar ningun dato");

        let mut s = HashMap::new();
        let t = login_as(&conn, &mut s, "1234", "1234");
        let data = dispatch("data", &json!({}), &t, &conn, &mut s).unwrap();
        assert_eq!(data["products"].as_array().unwrap().len(), 3);
        // la venta vieja (enero) no se carga al abrir, pero sigue guardada y el historial la encuentra
        assert_eq!(data["sales"].as_array().unwrap().len(), 0);
        let h = dispatch("history", &json!({"kind":"sales","from":"2026-01-01T00:00:00.000Z","to":""}), &t, &conn, &mut s).unwrap();
        assert_eq!(h["rows"].as_array().unwrap().len(), 1);
        assert_eq!(read_settings(&conn)["storeTitle"], "Abarrotes Viejo");

        // cobrar un producto viejo y uno SIN codigo de barras
        dispatch("open_cash_register", &json!({"openingAmount":100}), &t, &conn, &mut s).unwrap();
        dispatch("checkout", &json!({"clientId":"S-NUEVA","items":[{"sku":"BEB-0001","qty":1},{"sku":"ABA-0001","qty":2}],"payments":{"Efectivo":30.0}}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 9.0);
        assert_eq!(stock_of(&conn, "ABA-0001"), 18.0);
        // dar de alta un producto nuevo
        dispatch("save_product", &json!({"mode":"new","record":{"barcode":"7503","name":"Jugo","category":"Bebidas","price":15,"cost":9,"stock":4}}), &t, &conn, &mut s).unwrap();
        assert_eq!(list_items(&conn, "products").len(), 4);
        // corte Z con la venta nueva
        let z = dispatch("cash_cut", &json!({"type":"z"}), &t, &conn, &mut s).unwrap();
        assert_eq!(z["cut"]["total"], 30.0);
        // lo que no se vendio queda identico; la venta vieja sigue ahi
        untouched(&before, &conn, &["BOT-0001"]);
        assert!(get_item(&conn, "sales", "SALE-1700000000000").is_some());
        assert_eq!(list_items(&conn, "sales").len(), 2);
    }

    #[test]
    fn la_version_nueva_abre_una_base_de_la_v0_2_7_sin_perder_nada() {
        // v0.2.7: caja abierta a medio turno, cortes viejos, codigos de barras duplicados, sin permisos por rol
        let conn = old_db(&[
            ("users", "1234", old_user("1234", "1234", "admin")),
            ("users", "2001", old_user("2001", "5678", "cajero")),
            ("products", "BEB-0001", old_product("BEB-0001", "7501", "Agua", "Bebidas", 12.0, 10.0)),
            ("products", "GAL-0001", old_product("GAL-0001", "999", "Galleta A", "Botanas", 10.0, 3.0)),
            ("products", "GAL-0002", old_product("GAL-0002", "999", "Galleta B", "Botanas", 11.0, 4.0)),
            ("cash_state", "current", json!({"periodStart":"2026-10-01T08:00:00.000Z","openingAmount":200,"isOpen":true})),
            ("cash_cuts", "CORTEZ-1759000000000-abc123", json!({"id":"CORTEZ-1759000000000-abc123","type":"z","timestamp":"2026-09-30T21:00:00.000Z","periodStart":"2026-09-30T08:00:00.000Z","periodEnd":"2026-09-30T21:00:00.000Z","openingAmount":200,"total":540,"salesCount":12,"payments":{"Efectivo":540},"user":"Usuario 1234","notes":""})),
            ("sales", "SALE-1759300000000", json!({"id":"SALE-1759300000000","timestamp":"2026-10-01T09:00:00.000Z","itemsJson":"[{\"sku\":\"BEB-0001\",\"qty\":1}]","subtotal":12,"discount":0,"total":12,"paymentMethod":"Efectivo","paymentBreakdown":{"Efectivo":12},"user":"Usuario 2001","notes":"","profit":6})),
        ]);
        let before = snapshot(&conn);
        init_db(&conn);
        assert_eq!(before, snapshot(&conn), "abrir con la version nueva no debe cambiar ningun dato");

        let mut s = HashMap::new();
        // el cajero viejo entra y sigue con el turno que ya estaba abierto
        let c = login_as(&conn, &mut s, "2001", "5678");
        dispatch("checkout", &json!({"clientId":"S-NUEVA","items":[{"sku":"BEB-0001","qty":2}],"payments":{"Efectivo":24.0}}), &c, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 8.0);
        // el Z del cajero incluye la venta vieja del turno y la nueva
        let z = dispatch("cash_cut", &json!({"type":"z"}), &c, &conn, &mut s).unwrap();
        assert_eq!(z["cut"]["total"], 36.0);
        assert_eq!(z["cut"]["openingAmount"], 200.0);
        // los duplicados siguen igual: nunca se corrigen solos
        untouched(&before, &conn, &["GAL-0001", "GAL-0002"]);
        // el admin da de alta un producto: no puede reutilizar el codigo duplicado, y lo demas no cambia
        let a = login_as(&conn, &mut s, "1234", "1234");
        assert!(dispatch("save_product", &json!({"mode":"new","record":{"barcode":"999","name":"Galleta C","category":"Botanas","price":9,"cost":5}}), &a, &conn, &mut s).is_err());
        dispatch("save_product", &json!({"mode":"new","record":{"barcode":"7504","name":"Cafe","category":"Abarrotes","price":40,"cost":25,"stock":2}}), &a, &conn, &mut s).unwrap();
        assert_eq!(list_items(&conn, "products").len(), 4);
        untouched(&before, &conn, &["GAL-0001", "GAL-0002"]);
        // el corte viejo y la venta vieja siguen ahi
        assert!(get_item(&conn, "cash_cuts", "CORTEZ-1759000000000-abc123").is_some());
        assert!(get_item(&conn, "sales", "SALE-1759300000000").is_some());
    }

    #[test]
    fn la_cola_anota_cada_cambio_una_sola_vez() {
        let (conn, mut s, t) = fresh();
        clear_outbox(&conn);
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        dispatch("open_cash_register", &json!({"openingAmount":100}), &t, &conn, &mut s).unwrap();
        let items = json!([{"sku":"BEB-0001","barcode":"111","name":"Agua","qty":2,"price":12.0,"cost":6.0}]);
        dispatch("checkout", &json!({"clientId":"S1","items":items,"payments":{"Efectivo":24.0}}), &t, &conn, &mut s).unwrap();
        dispatch("checkout", &json!({"clientId":"S2","items":items,"payments":{"Efectivo":24.0}}), &t, &conn, &mut s).unwrap();
        let keys = outbox_keys(&conn);
        let n = |store: &str| keys.iter().filter(|(s, _)| s == store).count();
        assert_eq!(n("products"), 1, "el producto cambio 3 veces pero se anota una vez");
        assert_eq!(n("sales"), 2);
        assert_eq!(n("moves"), 2);
        assert_eq!(n("cash_cuts"), 1, "la apertura de caja");
        // lo que no se espejea no entra a la cola
        assert_eq!(n("cash_state"), 0);
        assert_eq!(n("settings"), 0);
    }

    #[test]
    fn lo_enviado_sale_de_la_cola_solo_si_no_cambio_mientras_se_enviaba() {
        let (conn, mut s, t) = fresh();
        clear_outbox(&conn);
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        put(&conn, "BEB-0002", "222", "Jugo", 15.0, 4.0);
        let (batch, keys) = build_push_batch(&conn, PUSH_BATCH);
        assert_eq!(batch["products"].as_array().unwrap().len(), 2);
        // mientras "viaja" el envio, se vende un jugo
        dispatch("open_cash_register", &json!({"openingAmount":0}), &t, &conn, &mut s).unwrap();
        dispatch("checkout", &json!({"clientId":"S1","items":[{"sku":"BEB-0002","qty":1,"price":15.0}],"payments":{"Efectivo":15.0}}), &t, &conn, &mut s).unwrap();
        ack_push_batch(&conn, &keys);
        let left = outbox_keys(&conn);
        assert!(!left.contains(&("products".into(), "BEB-0001".into())), "el agua ya se envio");
        assert!(left.contains(&("products".into(), "BEB-0002".into())), "el jugo cambio: debe reenviarse");
        // y el reenvio lleva el stock nuevo
        let (batch2, _) = build_push_batch(&conn, PUSH_BATCH);
        let jugo = batch2["products"].as_array().unwrap().iter().find(|p| p["internal_id"] == "BEB-0002").unwrap();
        assert_eq!(jugo["stock"], 3.0);
    }

    #[test]
    fn el_envio_nunca_lleva_contrasenas_y_las_ventas_llevan_su_detalle() {
        let (conn, mut s, t) = fresh();
        let admin = get_item(&conn, "users", "1234").unwrap();
        let hash = clean_text(admin.get("passwordHash"));
        let salt = clean_text(admin.get("salt"));
        assert!(!hash.is_empty() && !salt.is_empty());
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        dispatch("open_cash_register", &json!({"openingAmount":0}), &t, &conn, &mut s).unwrap();
        dispatch("checkout", &json!({"clientId":"S1","items":[{"sku":"BEB-0001","qty":2}],"payments":{"Efectivo":24.0}}), &t, &conn, &mut s).unwrap();
        dispatch("cancel_sale", &json!({"id":"S1"}), &t, &conn, &mut s).unwrap();
        let (batch, _) = build_push_batch(&conn, PUSH_BATCH);
        let text = batch.to_string();
        assert!(!text.contains(&hash) && !text.contains(&salt));
        assert!(!text.contains("passwordHash") && !text.contains("\"salt\"") && !text.contains("\"pin\""));
        // el usuario viaja con su identificador, nunca con el PIN
        assert!(clean_text(batch["users"][0].get("username")).starts_with("U-"));
        assert!(!text.contains("\"1234\""), "el PIN no sale de la caja");
        let sale = &batch["sales"][0];
        assert_eq!(sale["cancelled"], true);
        // la linea no traia codigo ni costo: se completan con el producto
        assert_eq!(sale["items"][0]["barcode"], "111");
        assert_eq!(sale["items"][0]["cost"], 6.0);
        assert_eq!(sale["items"][0]["qty"], 2.0);
        // sin permisos guardados viajan los de fabrica, completos
        outbox_enqueue_all(&conn).unwrap();
        let (batch, _) = build_push_batch(&conn, PUSH_BATCH);
        assert_eq!(batch["role_permissions"]["cajero"]["cashcut"], true);
        assert_eq!(batch["role_permissions"]["cajero"]["products"], false);
        assert_eq!(batch["role_permissions"]["encargado"]["products"], true);
    }

    #[test]
    fn borrar_viaja_como_borrado_con_sus_ultimos_datos() {
        let (conn, _s, _t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        clear_outbox(&conn);
        delete_item(&conn, "products", "BEB-0001").unwrap();
        let (batch, _) = build_push_batch(&conn, PUSH_BATCH);
        let p = &batch["products"][0];
        assert_eq!(p["deleted"], true);
        assert_eq!(p["name"], "Agua");
        assert_eq!(p["barcode"], "111");
    }

    #[test]
    fn la_carga_inicial_no_cambia_productos_ni_stock() {
        let (conn, mut s, t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        put(&conn, "BEB-0002", "", "Granel", 9.0, 7.0);
        dispatch("open_cash_register", &json!({"openingAmount":0}), &t, &conn, &mut s).unwrap();
        dispatch("checkout", &json!({"clientId":"S1","items":[{"sku":"BEB-0001","qty":1}],"payments":{"Efectivo":12.0}}), &t, &conn, &mut s).unwrap();
        clear_outbox(&conn);
        let before = snapshot(&conn);
        outbox_enqueue_all(&conn).unwrap();
        outbox_enqueue_all(&conn).unwrap();
        assert_eq!(before, snapshot(&conn), "la carga inicial solo lee");
        let has_perms = before.iter().any(|(st, _, _)| st == "role_permissions");
        let expected = before.iter().filter(|(st, _, _)| SYNC_STORES.contains(&st.as_str())).count() + if has_perms { 0 } else { 1 };
        assert_eq!(outbox_keys(&conn).len(), expected);
        // y armar los envios tampoco cambia nada
        let _ = build_push_batch(&conn, PUSH_BATCH);
        assert_eq!(before, snapshot(&conn));
    }

    // Prueba REAL contra Supabase con un negocio de prueba. Solo a mano:
    // `cargo test nube_de_punta_a_punta -- --ignored --nocapture`. Despues hay que borrar el negocio de prueba.
    #[test]
    #[ignore]
    fn nube_de_punta_a_punta() {
        let (conn, mut s, t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 12.0, 10.0);
        dispatch("open_cash_register", &json!({"openingAmount":50}), &t, &conn, &mut s).unwrap();
        dispatch("checkout", &json!({"clientId":"SALE-E2E-1","items":[{"sku":"BEB-0001","qty":2}],"payments":{"Efectivo":24.0}}), &t, &conn, &mut s).unwrap();
        dispatch("cash_cut", &json!({"type":"x"}), &t, &conn, &mut s).unwrap();
        let key = format!("TP-PRUEBA-{}", now_millis());
        let reg = rpc_call("pos_register_device", &json!({"p_license_key": key, "p_device_name": cloud_device_name(""), "p_app_version": "0.2.12-prueba", "p_business_name": "PRUEBA AUTOMATICA"})).unwrap();
        println!("negocio de prueba: {}  registro: status={}", key, reg["status"]);
        assert_eq!(reg["status"], "aprobado");
        let token = reg["token"].as_str().unwrap().to_string();
        let hb = rpc_call("pos_heartbeat", &json!({"p_token": token, "p_info": {"app_version":"0.2.12-prueba","device_name":"Tienda Prueba","cash_open":true}})).unwrap();
        assert_eq!(hb["status"], "aprobado");
        outbox_enqueue_all(&conn).unwrap();
        let (batch, keys) = build_push_batch(&conn, PUSH_BATCH);
        let r = rpc_call("pos_push", &json!({"p_token": token, "p_batch": batch})).unwrap();
        println!("push: {}", r);
        assert_eq!(r["applied"]["sales"], 1);
        assert_eq!(r["applied"]["products"], 1);
        assert_eq!(r["applied"]["cash_cuts"], 2);
        ack_push_batch(&conn, &keys);
        assert_eq!(outbox_count(&conn), 0);
        assert!(rpc_call("pos_push", &json!({"p_token": "f".repeat(64), "p_batch": {}})).is_err());
    }

    // ---------- licencias (v0.2.14) ----------
    // Las pruebas firman con una llave de prueba fija; la app real solo acepta la de la nube.

    fn test_signer() -> ed25519_dalek::SigningKey {
        let sk = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]);
        *TEST_LICENSE_KEY.lock().unwrap() = Some(sk.verifying_key().to_bytes());
        sk
    }
    fn signed(lic: &Value) -> (String, String) {
        use base64::Engine;
        use ed25519_dalek::Signer;
        let payload = lic.to_string();
        let sig = test_signer().sign(payload.as_bytes());
        (payload, base64::engine::general_purpose::STANDARD.encode(sig.to_bytes()))
    }
    fn lic(paid_until: chrono::NaiveDate, enforce: bool) -> Value {
        json!({"has_license": true, "license_key": "TP-TEST", "cut_day": 5, "monthly_amount": 350,
               "paid_until": paid_until.format("%Y-%m-%d").to_string(), "enforce": enforce,
               "unlock_secret": "abc123", "contact": "Pagos y soporte: 55 4297 3399",
               "min_version": null, "min_version_deadline": null, "server_time": now_iso()})
    }
    fn give(conn: &Connection, l: &Value) {
        let (p, s) = signed(l);
        store_signed_license(conn, &p, &s).unwrap();
    }
    fn today() -> chrono::NaiveDate { chrono::Local::now().date_naive() }
    fn days(n: i64) -> chrono::Duration { chrono::Duration::days(n) }
    fn state_of(conn: &Connection) -> String { clean_text(license_status_at(conn, Utc::now(), "0.2.14").get("state")) }

    // v0.2.23 + migracion 20261222000000: el superadmin enciende "farmacia" en Licencias y la
    // caja lo recibe en su licencia firmada (pos_license manda "modules").
    #[test]
    fn farmacia_se_enciende_y_se_apaga_con_la_licencia() {
        let (conn, mut s, t) = fresh();
        put(&conn, "MED-1", "750", "Paracetamol 500", 30.0, 0.0);
        dispatch("open_cash_register", &json!({"openingAmount": 100}), &t, &conn, &mut s).unwrap();
        // licencia de antes (sin "modules") y licencia con la lista vacia: apagado
        give(&conn, &lic(today() + days(20), false));
        assert!(!pharmacy_enabled(&conn));
        let mut l = lic(today() + days(20), false);
        l["modules"] = json!([]);
        give(&conn, &l);
        assert!(!pharmacy_enabled(&conn));
        // una licencia alterada (sin firma valida) no enciende nada
        let mut fake = l.clone();
        fake["modules"] = json!(["farmacia"]);
        let (_, sig_vieja) = signed(&l);
        assert!(store_signed_license(&conn, &fake.to_string(), &sig_vieja).is_err());
        assert!(!pharmacy_enabled(&conn));
        // un modulo que la caja no conoce no enciende farmacia
        l["modules"] = json!(["otro"]);
        give(&conn, &l);
        assert!(!pharmacy_enabled(&conn));
        // encendido desde el panel
        l["modules"] = json!(["Farmacia"]);
        give(&conn, &l);
        assert!(pharmacy_enabled(&conn), "se reconoce sin importar mayusculas");
        let st = dispatch("pharmacy_status", &json!({}), &t, &conn, &mut s).unwrap();
        assert_eq!(st["enabled"], true);
        assert_eq!(st["local"], false, "no se prendio a mano en la caja");
        // v0.2.26: la pantalla sabe que la enciende la licencia (casilla con palomita y tema Farmacia)
        let d = dispatch("data", &json!({}), &t, &conn, &mut s).unwrap();
        assert_eq!(d["pharmacy"], true);
        assert_eq!(d["pharmacyLicense"], true);
        assert_eq!(d["pharmacyLocal"], false);
        // el administrador de la caja no lo apaga mientras la licencia lo traiga
        dispatch("pharmacy_set", &json!({"enabled": false}), &t, &conn, &mut s).unwrap();
        assert!(pharmacy_enabled(&conn));
        // con el modulo encendido las entradas guardan lote y caducidad, y la existencia sube exacto
        dispatch("movement", &json!({"type":"entrada_compra","sku":"MED-1","quantity":2,"lot":"V1","expiry":day(-1),"reason":"Compra"}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "MED-1"), 2.0);
        assert_eq!(lot_qty(&conn, "MED-1", "V1"), 2.0);
        // apagado desde el panel: ya no pide lote, pero los lotes se quedan y lo caducado sigue sin venderse
        l["modules"] = json!([]);
        give(&conn, &l);
        assert!(!pharmacy_enabled(&conn));
        assert_eq!(lot_qty(&conn, "MED-1", "V1"), 2.0, "apagar no borra lotes");
        let err = dispatch("checkout", &json!({"clientId":"VF1","items":[{"sku":"MED-1","qty":1}],"payments":{"Efectivo":30.0}}), &t, &conn, &mut s).unwrap_err();
        assert!(err.starts_with("CADUCADO:"), "{}", err);
        assert_eq!(stock_of(&conn, "MED-1"), 2.0, "el rechazo no mueve la existencia");
        dispatch("movement", &json!({"type":"entrada_compra","sku":"MED-1","quantity":1,"lot":"X9","expiry":day(90),"reason":"Compra"}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "MED-1"), 3.0);
        assert_eq!(lot_qty(&conn, "MED-1", "X9"), 0.0, "apagado, la entrada no crea lote");
        lots_invariant(&conn, "MED-1");
    }

    #[test]
    fn la_licencia_avisa_3_dias_antes_y_solo_bloquea_con_el_bloqueo_encendido() {
        let (conn, mut s, t) = fresh();
        put(&conn, "BEB-0001", "111", "Agua", 10.0, 10.0);
        dispatch("open_cash_register", &json!({"openingAmount":0}), &t, &conn, &mut s).unwrap();
        // sin licencia: nunca bloquea
        assert_eq!(state_of(&conn), "sin_licencia");
        give(&conn, &lic(today() + days(4), true));
        assert_eq!(state_of(&conn), "ok", "4 dias antes: sin aviso");
        give(&conn, &lic(today() + days(3), true));
        let st = license_status_at(&conn, Utc::now(), "0.2.14");
        assert_eq!(st["state"], "aviso");
        assert_eq!(st["daysLeft"], 3);
        assert_eq!(st["contact"], "Pagos y soporte: 55 4297 3399");
        give(&conn, &lic(today() + days(1), true));
        assert_eq!(state_of(&conn), "aviso");
        dispatch("checkout", &json!({"clientId":"S1","items":[{"sku":"BEB-0001","qty":1}],"payments":{"Efectivo":10.0}}), &t, &conn, &mut s).unwrap();
        // dia de corte con el bloqueo APAGADO: solo avisa, se sigue vendiendo
        give(&conn, &lic(today(), false));
        assert_eq!(state_of(&conn), "vencido");
        dispatch("checkout", &json!({"clientId":"S2","items":[{"sku":"BEB-0001","qty":1}],"payments":{"Efectivo":10.0}}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 8.0);
        // dia de corte con el bloqueo ENCENDIDO y ya comprobado con la nube: bloqueado
        give(&conn, &lic(today(), true));
        assert_eq!(state_of(&conn), "bloqueado");
        let err = dispatch("checkout", &json!({"clientId":"S3","items":[{"sku":"BEB-0001","qty":1}],"payments":{"Efectivo":10.0}}), &t, &conn, &mut s).unwrap_err();
        assert!(err.starts_with("BLOQUEO:") && err.contains("55 4297 3399"), "{}", err);
        assert!(dispatch("save_product", &json!({"mode":"new","record":{"barcode":"9","name":"X","category":"B","price":1,"cost":1}}), &t, &conn, &mut s).is_err());
        assert!(dispatch("movement", &json!({"sku":"BEB-0001","type":"entrada_compra","quantity":5}), &t, &conn, &mut s).is_err());
        // pero se puede consultar y hacer el corte, y no se toco nada
        dispatch("data", &json!({}), &t, &conn, &mut s).unwrap();
        dispatch("cash_cut", &json!({"type":"x"}), &t, &conn, &mut s).unwrap();
        dispatch("cash_cut", &json!({"type":"z"}), &t, &conn, &mut s).unwrap();
        assert_eq!(stock_of(&conn, "BEB-0001"), 8.0);
        assert!(get_item(&conn, "sales", "S3").is_none());
        // al registrar el pago (la nube manda la nueva fecha) se libera
        give(&conn, &lic(today() + days(30), true));
        assert_eq!(state_of(&conn), "ok");
        dispatch("open_cash_register", &json!({"openingAmount":0}), &t, &conn, &mut s).unwrap();
    }

    #[test]
    fn sin_internet_hay_3_dias_de_gracia_despues_del_corte() {
        let (conn, _s, _t) = fresh();
        // la ultima vez que hablo con la nube fue ANTES del corte
        give(&conn, &lic(today() - days(1), true));
        patch_item(&conn, "license", "signed", &json!({"receivedAt": (Utc::now() - days(3)).to_rfc3339_opts(SecondsFormat::Millis, true)})).unwrap();
        assert_eq!(state_of(&conn), "gracia");
        give(&conn, &lic(today() - days(3), true));
        patch_item(&conn, "license", "signed", &json!({"receivedAt": (Utc::now() - days(5)).to_rfc3339_opts(SecondsFormat::Millis, true)})).unwrap();
        assert_eq!(state_of(&conn), "bloqueado", "despues de 3 dias sin comprobar se suspende");
    }

    #[test]
    fn el_codigo_por_telefono_desbloquea_7_dias() {
        let (conn, mut s, t) = fresh();
        // mismo algoritmo que private.unlock_code en Supabase (valor calculado alla)
        assert_eq!(unlock_code_for("TP-TEST", "abc123", chrono::NaiveDate::from_ymd_opt(2026, 10, 17).unwrap()), "C60EE64B");
        give(&conn, &lic(today() - days(1), true));
        assert_eq!(state_of(&conn), "bloqueado");
        assert!(dispatch("apply_unlock_code", &json!({"code":"ABCDEF12"}), &t, &conn, &mut s).is_err());
        let code = unlock_code_for("TP-TEST", "abc123", today());
        let st = dispatch("apply_unlock_code", &json!({"code": format!("{}-{}", &code[..4], code[4..].to_lowercase())}), &t, &conn, &mut s).unwrap();
        assert_eq!(st["state"], "ok");
        assert_eq!(st["daysLeft"], 7);
        assert_eq!(state_of(&conn), "ok");
        // el codigo de otro negocio no sirve
        assert!(dispatch("apply_unlock_code", &json!({"code": unlock_code_for("TP-OTRO", "abc123", today())}), &t, &conn, &mut s).is_err());
    }

    #[test]
    fn atrasar_el_reloj_o_alterar_la_licencia_no_evita_el_corte() {
        let (conn, _s, _t) = fresh();
        give(&conn, &lic(today() + days(2), true));
        assert_eq!(state_of(&conn), "aviso");
        // la nube ya vio una hora 6 dias adelante (4 despues del corte): atrasar el reloj de
        // la PC no sirve; y como pasaron mas de 3 dias sin comprobar, ya no hay gracia
        note_clock(&conn, &(Utc::now() + days(6)).to_rfc3339_opts(SecondsFormat::Millis, true));
        let st = license_status(&conn);
        assert_eq!(st["clockBack"], true);
        assert_eq!(st["state"], "bloqueado");
        // una licencia alterada (fecha cambiada a mano) ya no pasa la firma
        let (p, s) = signed(&lic(today() + days(1), true));
        let tampered = p.replace(&(today() + days(1)).format("%Y-%m-%d").to_string(), "2099-01-01");
        assert!(verify_license(&tampered, &s).is_none());
        assert!(store_signed_license(&conn, &tampered, &s).is_err());
    }

    #[test]
    fn la_version_minima_avisa_7_dias_y_luego_bloquea() {
        let (conn, _s, _t) = fresh();
        let mut l = lic(today() + days(30), true);
        l["min_version"] = json!("9.9.9");
        l["min_version_deadline"] = json!((Utc::now() + days(5)).to_rfc3339_opts(SecondsFormat::Millis, true));
        give(&conn, &l);
        assert_eq!(state_of(&conn), "aviso_version");
        l["min_version_deadline"] = json!((Utc::now() - days(1)).to_rfc3339_opts(SecondsFormat::Millis, true));
        give(&conn, &l);
        assert_eq!(state_of(&conn), "bloqueado");
        // con el bloqueo apagado solo avisa
        l["enforce"] = json!(false);
        give(&conn, &l);
        assert_eq!(state_of(&conn), "aviso_version");
        // una version igual o mas nueva no avisa
        l["min_version"] = json!("0.2.14");
        give(&conn, &l);
        assert_eq!(state_of(&conn), "ok");
    }

    // Servidor local que permite a la prueba de pantalla (tests/ui-smoke.mjs) usar la
    // logica REAL del programa. Solo se arranca a mano: `cargo test ui_bridge -- --ignored`.
    // Servidor de la caja por Wi-Fi para la prueba de pantalla (tests/ui-smoke.mjs, caso 18).
    // Usa la misma ruta (lan_route) que la app, con una base en memoria. Codigo fijo 246810.
    #[test]
    #[ignore]
    fn lan_bridge() {
        let port = std::env::var("TEST_LAN_PORT").unwrap_or_else(|_| "8766".into());
        let listener = TcpListener::bind(format!("127.0.0.1:{}", port)).unwrap();
        let (conn, sessions, t) = fresh();
        let mut sessions = sessions;
        put(&conn, "BEB-0001", "111", "Agua", 12.5, 10.0);
        dispatch("open_cash_register", &json!({"openingAmount":100}), &t, &conn, &mut sessions).unwrap();
        dispatch("lan_set", &json!({"enabled":true}), &t, &conn, &mut sessions).unwrap();
        let mut cfg = lan_cfg(&conn);
        cfg["code"] = json!("246810");
        create_item(&conn, "lan", "config", &cfg).unwrap();
        let cell = std::cell::RefCell::new(sessions);
        for stream in listener.incoming() {
            let mut stream = match stream { Ok(s) => s, Err(_) => continue };
            let req = match read_http_request(&mut stream) { Some(r) => r, None => continue };
            if req.path == "/__test/item" {
                let b: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
                let item = get_item(&conn, &clean_text(b.get("store")), &clean_text(b.get("id"))).unwrap_or(json!(null));
                http_reply(&mut stream, 200, "application/json", item.to_string().as_bytes());
                continue;
            }
            if req.path == "/__test/sales" {
                http_reply(&mut stream, 200, "application/json", json!(list_items(&conn, "sales")).to_string().as_bytes());
                continue;
            }
            let with_conn = |f: &mut dyn FnMut(&Connection, &mut HashMap<String, Session>) -> (u16, Value)| -> Option<(u16, Value)> {
                let mut s = cell.borrow_mut();
                Some(f(&conn, &mut s))
            };
            let (st, ct, body) = lan_route(&req, &with_conn);
            http_reply(&mut stream, st, ct, &body);
        }
    }

    #[test]
    #[ignore]
    fn ui_bridge() {
        let port = std::env::var("TEST_BRIDGE_PORT").unwrap_or_else(|_| "8765".into());
        let listener = TcpListener::bind(format!("127.0.0.1:{}", port)).unwrap();
        let (mut conn, mut sessions, _t) = fresh();
        for stream in listener.incoming() {
            let mut stream = match stream { Ok(s) => s, Err(_) => continue };
            let mut buf: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 4096];
            let (header_end, content_len) = loop {
                let n = match stream.read(&mut chunk) { Ok(n) => n, Err(_) => 0 };
                if n == 0 { break (0, 0); }
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
                    let cl = head.lines().find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))).unwrap_or(0);
                    break (pos + 4, cl);
                }
            };
            if header_end == 0 { continue; }
            while buf.len() < header_end + content_len {
                let n = stream.read(&mut chunk).unwrap_or(0);
                if n == 0 { break; }
                buf.extend_from_slice(&chunk[..n]);
            }
            let body: Value = serde_json::from_slice(&buf[header_end..]).unwrap_or(json!({}));
            let op = body["op"].as_str().unwrap_or("").to_string();
            let token = body["sessionToken"].as_str().unwrap_or("").to_string();
            let payload = body.get("payload").cloned().unwrap_or(json!({}));
            let out: Value = match op.as_str() {
                "__test_reset" => {
                    let (c, s, _) = fresh();
                    conn = c; sessions = s;
                    json!({"ok": true})
                }
                "__test_apply_command" => {
                    let (status, result) = apply_command(&conn, &payload);
                    json!({"ok": true, "status": status, "result": result})
                }
                "__test_put_product" => {
                    let sku = clean_text(payload.get("sku"));
                    create_item(&conn, "products", &sku, &payload).unwrap();
                    json!({"ok": true})
                }
                // licencia firmada con la llave de prueba: vence en `days` dias (0 = hoy)
                "__test_license" => {
                    let d = num_of(payload.get("days")) as i64;
                    let mut l = lic(today() + days(d), truthy_opt(payload.get("enforce")));
                    if let Some(mv) = payload.get("minVersion") { l["min_version"] = mv.clone(); }
                    if let Some(m) = payload.get("modules") { l["modules"] = m.clone(); }
                    give(&conn, &l);
                    license_status(&conn)
                }
                // codigo por telefono de hoy para la licencia de prueba
                "__test_unlock_code" => json!({"code": unlock_code_for("TP-TEST", "abc123", today())}),
                // registro con cualquier forma y fecha (p. ej. una venta de hace 60 dias)
                "__test_put_item" => {
                    let store = clean_text(payload.get("store"));
                    let id = clean_text(payload.get("id"));
                    create_item(&conn, &store, &id, payload.get("data").unwrap_or(&json!({}))).unwrap();
                    json!({"ok": true})
                }
                // carga rapida de N ventas (con sus 2 movimientos) repartidas en los ultimos 60 dias,
                // para la prueba de volumen. No pasa por el cobro: solo llena el historial.
                "__test_bulk_sales" => {
                    let n = num_of(payload.get("n")) as i64;
                    conn.execute_batch("BEGIN").unwrap();
                    for i in 0..n {
                        let ts = (Utc::now() - chrono::Duration::minutes((n - i) * 60 * 24 * 60 / n.max(1))).to_rfc3339_opts(SecondsFormat::Millis, true);
                        let id = format!("BULK-{}", i);
                        let items = json!([{"sku":"GRA-0001","qty":1,"name":"Granel","price":9.0,"cost":4.5},{"sku":"GRA-0001","qty":1,"name":"Granel","price":9.0,"cost":4.5}]).to_string();
                        create_item(&conn, "sales", &id, &json!({"id":id,"timestamp":ts,"itemsJson":items,"subtotal":18.0,"discount":0,"total":18.0,"paymentMethod":"Efectivo","paymentBreakdown":{"Efectivo":18.0},"user":"Admin","notes":"","profit":9.0})).unwrap();
                        for k in 0..2 {
                            let mid = format!("MOV-BULK-{}-{}", i, k);
                            create_item(&conn, "moves", &mid, &json!({"id":mid,"timestamp":ts,"type":"venta","sku":"GRA-0001","productName":"Granel","quantity":-1,"stockBefore":0,"stockAfter":0,"unitCost":4.5,"totalCost":-4.5,"reason":"Venta POS","reference":id,"user":"Admin","notes":""})).unwrap();
                        }
                    }
                    conn.execute_batch("COMMIT").unwrap();
                    json!({"ok": true})
                }
                // N movimientos de venta de un producto repartidos en los ultimos 25 dias (prueba de rapidez)
                "__test_bulk_moves" => {
                    let n = num_of(payload.get("n")) as i64;
                    let sku = clean_text(payload.get("sku"));
                    conn.execute_batch("BEGIN").unwrap();
                    for i in 0..n {
                        let ts = (Utc::now() - chrono::Duration::minutes(i * 60 * 24 * 25 / n.max(1))).to_rfc3339_opts(SecondsFormat::Millis, true);
                        let mid = format!("MOV-BULKM-{}", i);
                        create_item(&conn, "moves", &mid, &json!({"id":mid,"timestamp":ts,"type":"venta","sku":sku,"productName":"Producto","quantity":-1,"stockBefore":5,"stockAfter":4,"unitCost":5,"totalCost":-5,"reason":"Venta POS","reference":format!("S-{}", i),"user":"Admin","notes":""})).unwrap();
                    }
                    conn.execute_batch("COMMIT").unwrap();
                    json!({"ok": true})
                }
                "__test_get_product" => {
                    let sku = clean_text(payload.get("sku"));
                    get_item(&conn, "products", &sku).unwrap_or(json!(null))
                }
                // identificador interno de un usuario (lo que conoce el panel), sin datos de su PIN
                "__test_user_uid" => {
                    let username = clean_text(payload.get("username"));
                    json!({"uid": get_item(&conn, "users", &username).map(|u| clean_text(u.get("uid"))).unwrap_or_default()})
                }
                _ => match dispatch(&op, &payload, &token, &conn, &mut sessions) {
                    Ok(v) => v,
                    Err(msg) => json!({"ok": false, "error": msg}),
                },
            };
            let text = out.to_string();
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", text.len(), text);
            let _ = stream.write_all(resp.as_bytes());
        }
    }
}
