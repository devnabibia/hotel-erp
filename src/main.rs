//! Hotel + Restaurant ERP: rooms, guests, bookings, menu, orders, invoices.
//! Money is stored as integer cents. Dates are "YYYY-MM-DD" strings.

use axum::{
    extract::{Path, Query, Request, State},
    http::{header, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use axum::{body::Bytes, http::HeaderMap};
use hmac::{Hmac, Mac};
use sha2::{Sha256, Sha512};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use argon2::{
    password_hash::SaltString, Argon2, PasswordHash, PasswordHasher, PasswordVerifier,
};
use rand::rngs::OsRng;
use rusqlite::{params, types::ValueRef, Connection, ErrorCode, ToSql};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex};

type Db = Arc<Mutex<Connection>>;
type HmacSha256 = Hmac<Sha256>;
type HmacSha512 = Hmac<Sha512>;
type Res = Result<Json<Value>, AppError>;

// ---------- errors ----------
struct AppError(StatusCode, String);

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<rusqlite::Error> for AppError {
    fn from(e: rusqlite::Error) -> Self {
        match e {
            rusqlite::Error::QueryReturnedNoRows => {
                AppError(StatusCode::NOT_FOUND, "not found".into())
            }
            rusqlite::Error::SqliteFailure(f, _) if f.code == ErrorCode::ConstraintViolation => {
                AppError(StatusCode::CONFLICT, "constraint violation (duplicate or bad reference)".into())
            }
            other => {
                eprintln!("database error: {other}"); // details stay in the server log
                AppError(StatusCode::INTERNAL_SERVER_ERROR, "internal error".into())
            }
        }
    }
}

fn bad(msg: &str) -> AppError {
    AppError(StatusCode::BAD_REQUEST, msg.into())
}

// ---------- schema ----------
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS rooms(
  id INTEGER PRIMARY KEY, number TEXT NOT NULL UNIQUE, kind TEXT NOT NULL,
  rate_cents INTEGER NOT NULL CHECK(rate_cents >= 0),
  status TEXT NOT NULL DEFAULT 'available');
CREATE TABLE IF NOT EXISTS guests(
  id INTEGER PRIMARY KEY, name TEXT NOT NULL, phone TEXT, email TEXT, notes TEXT);
CREATE TABLE IF NOT EXISTS bookings(
  id INTEGER PRIMARY KEY,
  guest_id INTEGER NOT NULL REFERENCES guests(id),
  room_id INTEGER NOT NULL REFERENCES rooms(id),
  check_in TEXT NOT NULL, check_out TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'reserved');
CREATE TABLE IF NOT EXISTS menu_items(
  id INTEGER PRIMARY KEY, name TEXT NOT NULL, category TEXT NOT NULL,
  price_cents INTEGER NOT NULL CHECK(price_cents >= 0),
  active INTEGER NOT NULL DEFAULT 1);
CREATE TABLE IF NOT EXISTS orders(
  id INTEGER PRIMARY KEY,
  booking_id INTEGER REFERENCES bookings(id),
  table_no TEXT,
  status TEXT NOT NULL DEFAULT 'open',
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
CREATE TABLE IF NOT EXISTS order_items(
  id INTEGER PRIMARY KEY,
  order_id INTEGER NOT NULL REFERENCES orders(id),
  menu_item_id INTEGER NOT NULL REFERENCES menu_items(id),
  qty INTEGER NOT NULL CHECK(qty > 0),
  unit_price_cents INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS users(
  id INTEGER PRIMARY KEY, name TEXT NOT NULL, role TEXT NOT NULL,
  api_key TEXT NOT NULL UNIQUE);
CREATE TABLE IF NOT EXISTS stock_items(
  id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, unit TEXT NOT NULL,
  qty REAL NOT NULL DEFAULT 0, reorder_level REAL NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS recipes(
  menu_item_id INTEGER NOT NULL REFERENCES menu_items(id),
  stock_item_id INTEGER NOT NULL REFERENCES stock_items(id),
  qty_per_unit REAL NOT NULL CHECK(qty_per_unit > 0),
  PRIMARY KEY(menu_item_id, stock_item_id));
CREATE TABLE IF NOT EXISTS staff(
  id INTEGER PRIMARY KEY, name TEXT NOT NULL, role TEXT NOT NULL,
  phone TEXT, active INTEGER NOT NULL DEFAULT 1);
CREATE TABLE IF NOT EXISTS housekeeping_tasks(
  id INTEGER PRIMARY KEY, room_id INTEGER NOT NULL REFERENCES rooms(id),
  staff_id INTEGER REFERENCES staff(id), status TEXT NOT NULL DEFAULT 'pending',
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
CREATE TABLE IF NOT EXISTS shifts(
  id INTEGER PRIMARY KEY, staff_id INTEGER NOT NULL REFERENCES staff(id),
  day TEXT NOT NULL, start TEXT NOT NULL, \"end\" TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS credentials(
  user_id INTEGER PRIMARY KEY REFERENCES users(id), password_hash TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS sessions(
  token TEXT PRIMARY KEY, user_id INTEGER NOT NULL REFERENCES users(id),
  expires_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS login_failures(
  name TEXT NOT NULL, at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
CREATE TABLE IF NOT EXISTS mpesa_requests(
  id INTEGER PRIMARY KEY, checkout_request_id TEXT NOT NULL UNIQUE,
  booking_id INTEGER REFERENCES bookings(id), order_id INTEGER REFERENCES orders(id),
  phone TEXT NOT NULL, amount_cents INTEGER NOT NULL,
  status TEXT NOT NULL DEFAULT 'pending', receipt TEXT, result_desc TEXT,
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
CREATE TABLE IF NOT EXISTS audit_log(
  id INTEGER PRIMARY KEY, at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  user TEXT NOT NULL, role TEXT NOT NULL, method TEXT NOT NULL,
  path TEXT NOT NULL, status INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS card_requests(
  id INTEGER PRIMARY KEY, provider_ref TEXT NOT NULL UNIQUE,
  booking_id INTEGER REFERENCES bookings(id), order_id INTEGER REFERENCES orders(id),
  amount_cents INTEGER NOT NULL, checkout_url TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'pending', transaction_id TEXT,
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
CREATE TABLE IF NOT EXISTS kitchen_tickets(
  order_id INTEGER PRIMARY KEY REFERENCES orders(id),
  status TEXT NOT NULL DEFAULT 'new', started INTEGER NOT NULL DEFAULT 0,
  updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
CREATE TABLE IF NOT EXISTS payments(
  id INTEGER PRIMARY KEY,
  booking_id INTEGER REFERENCES bookings(id), order_id INTEGER REFERENCES orders(id),
  amount_cents INTEGER NOT NULL CHECK(amount_cents > 0),
  method TEXT NOT NULL CHECK(method IN ('cash','card','mpesa')),
  reference TEXT, created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
CREATE TABLE IF NOT EXISTS salaries(
  staff_id INTEGER PRIMARY KEY REFERENCES staff(id),
  monthly_cents INTEGER NOT NULL CHECK(monthly_cents >= 0));
CREATE TABLE IF NOT EXISTS payslips(
  id INTEGER PRIMARY KEY, staff_id INTEGER NOT NULL REFERENCES staff(id),
  month TEXT NOT NULL, gross_cents INTEGER NOT NULL,
  deductions_cents INTEGER NOT NULL, net_cents INTEGER NOT NULL,
  UNIQUE(staff_id, month));
CREATE TABLE IF NOT EXISTS suppliers(
  id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, phone TEXT);
CREATE TABLE IF NOT EXISTS purchase_orders(
  id INTEGER PRIMARY KEY, supplier_id INTEGER NOT NULL REFERENCES suppliers(id),
  stock_item_id INTEGER NOT NULL REFERENCES stock_items(id),
  qty REAL NOT NULL CHECK(qty > 0), cost_cents INTEGER NOT NULL CHECK(cost_cents >= 0),
  status TEXT NOT NULL DEFAULT 'ordered', created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
CREATE TABLE IF NOT EXISTS refunds(
  id INTEGER PRIMARY KEY,
  booking_id INTEGER REFERENCES bookings(id), order_id INTEGER REFERENCES orders(id),
  amount_cents INTEGER NOT NULL CHECK(amount_cents > 0),
  method TEXT NOT NULL CHECK(method IN ('cash','card','mpesa')),
  reason TEXT NOT NULL, reference TEXT, created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
CREATE VIEW IF NOT EXISTS ledger AS
  SELECT booking_id, order_id, amount_cents, method, created_at FROM payments
  UNION ALL SELECT booking_id, order_id, -amount_cents, method, created_at FROM refunds;
CREATE TABLE IF NOT EXISTS rate_rules(
  id INTEGER PRIMARY KEY, name TEXT NOT NULL, percent INTEGER NOT NULL,
  start_date TEXT NOT NULL, end_date TEXT NOT NULL, weekends_only INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS night_adjustments(
  booking_id INTEGER NOT NULL REFERENCES bookings(id), night TEXT NOT NULL,
  delta_cents INTEGER NOT NULL, PRIMARY KEY(booking_id, night));
CREATE TABLE IF NOT EXISTS expenses(
  id INTEGER PRIMARY KEY, category TEXT NOT NULL, description TEXT NOT NULL,
  amount_cents INTEGER NOT NULL CHECK(amount_cents > 0),
  expense_date TEXT NOT NULL DEFAULT (date('now')),
  payment_method TEXT NOT NULL DEFAULT 'cash' CHECK(payment_method IN ('cash','mpesa','card','bank_transfer')),
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
";

/// Add columns that databases created by earlier versions do not have.
fn migrate(c: &Connection) -> rusqlite::Result<()> {
    let has_notes: i64 = c.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('guests') WHERE name='notes'", [], |r| r.get(0))?;
    if has_notes == 0 {
        c.execute_batch("ALTER TABLE guests ADD COLUMN notes TEXT")?;
    }
    let has_rate: i64 = c.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('bookings') WHERE name='rate_cents'", [], |r| r.get(0))?;
    if has_rate == 0 {
        // Existing bookings can only be given the room's rate as it is now.
        c.execute_batch("BEGIN; ALTER TABLE bookings ADD COLUMN rate_cents INTEGER;
            UPDATE bookings SET rate_cents=(SELECT rate_cents FROM rooms WHERE id=room_id); COMMIT;")?;
    }
    for (table, col, def) in [("users", "active", "INTEGER NOT NULL DEFAULT 1"), ("login_failures", "source", "TEXT NOT NULL DEFAULT ''")] {
        let n: i64 = c.query_row(&format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name='{col}'"), [], |r| r.get(0))?;
        if n == 0 { c.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {col} {def}"))?; }
    }
    c.execute_batch("CREATE TRIGGER IF NOT EXISTS booking_rate AFTER INSERT ON bookings
        WHEN NEW.rate_cents IS NULL BEGIN
          UPDATE bookings SET rate_cents=(SELECT rate_cents FROM rooms WHERE id=NEW.room_id) WHERE id=NEW.id;
        END;")?;
    Ok(())
}

// ---------- helpers ----------
/// Run a query and return every row as a JSON object keyed by column name.
fn rows(c: &Connection, sql: &str, p: &[&dyn ToSql]) -> rusqlite::Result<Vec<Value>> {
    let mut st = c.prepare(sql)?;
    let names: Vec<String> = st.column_names().iter().map(|s| s.to_string()).collect();
    let it = st.query_map(p, |r| {
        let mut m = Map::new();
        for (i, n) in names.iter().enumerate() {
            let v = match r.get_ref(i)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(x) => json!(x),
                ValueRef::Real(x) => json!(x),
                ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
                ValueRef::Blob(_) => Value::Null,
            };
            m.insert(n.clone(), v);
        }
        Ok(Value::Object(m))
    })?;
    let out: rusqlite::Result<Vec<Value>> = it.collect();
    out
}

/// Prices are VAT-inclusive. VAT_PCT (default 0) is the rate; returns (rate, VAT contained in gross).
fn vat_included(gross: i64) -> (f64, i64) {
    let pct: f64 = std::env::var("VAT_PCT").ok().and_then(|v| v.parse().ok()).unwrap_or(0.0);
    (pct, (gross as f64 * pct / (100.0 + pct)).round() as i64)
}

/// Shifts report dates to local time. TZ_OFFSET_HOURS=3 for Kenya; default 0 (UTC).
fn tz_mod() -> String {
    let h: i64 = std::env::var("TZ_OFFSET_HOURS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    format!("{:+} hours", h.clamp(-12, 14))
}

fn hotel_name() -> String {
    std::env::var("HOTEL_NAME").unwrap_or_else(|_| "Hotel".into())
}

fn status_of(c: &Connection, table: &str, id: i64) -> rusqlite::Result<String> {
    c.query_row(&format!("SELECT status FROM {table} WHERE id=?1"), [id], |r| r.get(0))
}

// ---------- rooms ----------
#[derive(Deserialize)]
struct NewRoom { number: String, kind: String, rate_cents: i64 }

async fn create_room(State(db): State<Db>, Json(b): Json<NewRoom>) -> Res {
    let c = db.lock().unwrap();
    c.execute(
        "INSERT INTO rooms(number,kind,rate_cents) VALUES(?1,?2,?3)",
        params![b.number, b.kind, b.rate_cents],
    )?;
    Ok(Json(json!({ "id": c.last_insert_rowid() })))
}

async fn list_rooms(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    Ok(Json(json!(rows(&c, "SELECT * FROM rooms ORDER BY number", &[])?)))
}

/// Mark a room available again after housekeeping.
async fn room_ready(State(db): State<Db>, Path(id): Path<i64>) -> Res {
    let c = db.lock().unwrap();
    let n = c.execute(
        "UPDATE rooms SET status='available' WHERE id=?1 AND status='cleaning'",
        [id],
    )?;
    if n == 0 { return Err(bad("room is not in 'cleaning' status")); }
    Ok(Json(json!({ "ok": true })))
}

// ---------- guests ----------
#[derive(Deserialize)]
struct NewGuest { name: String, phone: Option<String>, email: Option<String> }

async fn create_guest(State(db): State<Db>, Json(b): Json<NewGuest>) -> Res {
    let c = db.lock().unwrap();
    c.execute(
        "INSERT INTO guests(name,phone,email) VALUES(?1,?2,?3)",
        params![b.name, b.phone, b.email],
    )?;
    Ok(Json(json!({ "id": c.last_insert_rowid() })))
}

async fn list_guests(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    Ok(Json(json!(rows(&c, "SELECT * FROM guests ORDER BY name", &[])?)))
}

/// One guest with every booking and what they were charged and paid (same rules as `invoice`).
async fn guest_profile(State(db): State<Db>, Path(id): Path<i64>) -> Res {
    let c = db.lock().unwrap();
    let guest = rows(&c, "SELECT * FROM guests WHERE id=?1", &[&id])?
        .into_iter()
        .next()
        .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let mut stays = rows(
        &c,
        "SELECT b.id AS booking_id, r.number AS room, b.check_in, b.check_out, b.status,
                MAX(1, CAST(julianday(b.check_out) - julianday(b.check_in) AS INTEGER)) AS nights,
                b.rate_cents, (SELECT COALESCE(SUM(a.delta_cents),0) FROM night_adjustments a WHERE a.booking_id=b.id AND a.night>=b.check_in AND a.night<b.check_out) AS rate_adjustment_cents,
                (SELECT COALESCE(SUM(oi.qty * oi.unit_price_cents),0) FROM orders o
                   JOIN order_items oi ON oi.order_id=o.id WHERE o.booking_id=b.id) AS restaurant_cents,
                (SELECT COALESCE(SUM(amount_cents),0) FROM ledger WHERE booking_id=b.id) AS paid_cents
         FROM bookings b JOIN rooms r ON r.id=b.room_id
         WHERE b.guest_id=?1 ORDER BY b.check_in DESC, b.id DESC",
        &[&id],
    )?;
    // count, nights, charged, paid, balance. Only stays that actually started are charged.
    let (mut count, mut nights, mut charged, mut paid, mut balance) = (0, 0, 0, 0, 0);
    for s in &mut stays {
        let n = |k: &str| s[k].as_i64().unwrap_or(0);
        let (stay_nights, stay_paid) = (n("nights"), n("paid_cents"));
        let total = if s["status"] == "cancelled" { 0 } else { stay_nights * n("rate_cents") + n("rate_adjustment_cents") + n("restaurant_cents") };
        paid += stay_paid;
        if s["status"] == "checked_in" || s["status"] == "checked_out" {
            count += 1;
            nights += stay_nights;
            charged += total;
            balance += total - stay_paid;
        }
        s["total_cents"] = json!(total);
    }
    Ok(Json(json!({
        "guest": guest,
        "summary": { "stays": count, "nights": nights, "charged_cents": charged,
                     "paid_cents": paid, "balance_due_cents": balance },
        "stays": stays
    })))
}

async fn update_guest(State(db): State<Db>, Path(id): Path<i64>, Json(b): Json<GuestEdit>) -> Res {
    if b.name.trim().is_empty() {
        return Err(bad("name is required"));
    }
    let c = db.lock().unwrap();
    let n = c.execute(
        "UPDATE guests SET name=?1, phone=?2, email=?3, notes=?4 WHERE id=?5",
        params![b.name.trim(), b.phone, b.email, b.notes, id],
    )?;
    if n == 0 {
        return Err(rusqlite::Error::QueryReturnedNoRows.into());
    }
    Ok(Json(json!({ "id": id })))
}

#[derive(Deserialize)]
struct GuestEdit { name: String, phone: Option<String>, email: Option<String>, notes: Option<String> }

async fn update_room(State(db): State<Db>, Path(id): Path<i64>, Json(b): Json<NewRoom>) -> Res {
    if b.number.trim().is_empty() || b.kind.trim().is_empty() || b.rate_cents < 0 {
        return Err(bad("number, kind and a rate of 0 or more are required"));
    }
    let c = db.lock().unwrap();
    let n = c.execute("UPDATE rooms SET number=?1, kind=?2, rate_cents=?3 WHERE id=?4",
        params![b.number.trim(), b.kind.trim(), b.rate_cents, id])?;
    if n == 0 { return Err(rusqlite::Error::QueryReturnedNoRows.into()); }
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct StayChange { room_id: Option<i64>, check_out: Option<String> }

/// Extend or shorten a stay, and/or move it to another room. The agreed nightly rate is kept.
async fn change_stay(State(db): State<Db>, Path(id): Path<i64>, Json(b): Json<StayChange>) -> Res {
    let c = db.lock().unwrap();
    let tx = c.unchecked_transaction()?;
    let (status, old_room, check_in, old_out): (String, i64, String, String) = tx.query_row(
        "SELECT status, room_id, check_in, check_out FROM bookings WHERE id=?1", [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    if status != "reserved" && status != "checked_in" {
        return Err(bad("only reserved or checked-in stays can be changed"));
    }
    let room = b.room_id.unwrap_or(old_room);
    let out = b.check_out.unwrap_or_else(|| old_out.clone());
    let valid: bool = tx.query_row("SELECT COALESCE(date(?1)=?1 AND ?1 > ?2, 0)", params![out, check_in], |r| r.get(0))?;
    if !valid { return Err(bad("check_out must be a date (YYYY-MM-DD) after check_in")); }
    let clash: i64 = tx.query_row(
        "SELECT COUNT(*) FROM bookings WHERE id<>?1 AND room_id=?2 AND status IN ('reserved','checked_in')
           AND check_in < ?4 AND check_out > ?3",
        params![id, room, check_in, out], |r| r.get(0))?;
    if clash > 0 {
        return Err(AppError(StatusCode::CONFLICT, "room is not available for those dates".into()));
    }
    if room != old_room && status == "checked_in" {
        if status_of(&tx, "rooms", room)? != "available" {
            return Err(bad("the new room is not free and clean"));
        }
        tx.execute("UPDATE rooms SET status='occupied' WHERE id=?1", [room])?;
        tx.execute("UPDATE rooms SET status='cleaning' WHERE id=?1", [old_room])?;
        tx.execute("INSERT INTO housekeeping_tasks(room_id) VALUES(?1)", [old_room])?;
    }
    tx.execute("UPDATE bookings SET room_id=?1, check_out=?2 WHERE id=?3", params![room, out, id])?;
    // Nights dropped lose their price; newly added nights get today's rules.
    tx.execute("DELETE FROM night_adjustments WHERE booking_id=?1 AND night>=?2", params![id, out])?;
    if out > old_out { price_nights(&tx, id, &old_out, &out)?; }
    tx.commit()?;
    Ok(Json(json!({ "ok": true })))
}

// ---------- suppliers and purchase orders ----------
#[derive(Deserialize)]
struct NewSupplier { name: String, phone: Option<String> }
#[derive(Deserialize)]
struct NewPurchase { supplier_id: i64, stock_item_id: i64, qty: f64, cost_cents: i64 }

async fn create_supplier(State(db): State<Db>, Json(b): Json<NewSupplier>) -> Res {
    if b.name.trim().is_empty() { return Err(bad("name is required")); }
    let c = db.lock().unwrap();
    c.execute("INSERT INTO suppliers(name,phone) VALUES(?1,?2)", params![b.name.trim(), b.phone])?;
    Ok(Json(json!({ "id": c.last_insert_rowid() })))
}

async fn list_suppliers(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    Ok(Json(json!(rows(&c, "SELECT * FROM suppliers ORDER BY name", &[])?)))
}

async fn create_purchase(State(db): State<Db>, Json(b): Json<NewPurchase>) -> Res {
    if b.qty <= 0.0 || b.cost_cents < 0 { return Err(bad("qty must be positive and cost not negative")); }
    let c = db.lock().unwrap();
    c.execute("INSERT INTO purchase_orders(supplier_id,stock_item_id,qty,cost_cents) VALUES(?1,?2,?3,?4)",
        params![b.supplier_id, b.stock_item_id, b.qty, b.cost_cents])?;
    Ok(Json(json!({ "id": c.last_insert_rowid() })))
}

async fn list_purchases(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    Ok(Json(json!(rows(&c, "SELECT p.id, s.name AS supplier, i.name AS item, p.qty, i.unit, p.cost_cents, p.status, p.created_at
        FROM purchase_orders p JOIN suppliers s ON s.id=p.supplier_id JOIN stock_items i ON i.id=p.stock_item_id
        ORDER BY p.id DESC", &[])?)))
}

/// Receiving adds the stock and records the cost as an expense; each order closes only once.
async fn close_purchase(State(db): State<Db>, Path((id, action)): Path<(i64, String)>) -> Res {
    let status = match action.as_str() { "receive" => "received", "cancel" => "cancelled", _ => return Err(bad("unknown action")) };
    let c = db.lock().unwrap();
    let tx = c.unchecked_transaction()?;
    if tx.execute("UPDATE purchase_orders SET status=?1 WHERE id=?2 AND status='ordered'", params![status, id])? == 0 {
        return Err(bad("purchase order not found or already closed"));
    }
    if status == "received" {
        tx.execute("UPDATE stock_items SET qty = qty + (SELECT qty FROM purchase_orders WHERE id=?1)
            WHERE id=(SELECT stock_item_id FROM purchase_orders WHERE id=?1)", [id])?;
        tx.execute("INSERT INTO expenses(category,description,amount_cents)
            SELECT 'supplies', 'Purchase order #' || id, cost_cents FROM purchase_orders WHERE id=?1 AND cost_cents > 0", [id])?;
    }
    tx.commit()?;
    Ok(Json(json!({ "ok": true })))
}

// ---------- account controls (admin) ----------
#[derive(Deserialize)]
struct Active { active: i64 }

async fn set_active(State(db): State<Db>, Path(id): Path<i64>, Json(b): Json<Active>) -> Res {
    let c = db.lock().unwrap();
    if b.active == 0 {
        let others: i64 = c.query_row("SELECT COUNT(*) FROM users WHERE role='admin' AND active=1 AND id<>?1", [id], |r| r.get(0))?;
        if others == 0 { return Err(bad("cannot disable the only active admin")); }
    }
    if c.execute("UPDATE users SET active=?1 WHERE id=?2", params![(b.active != 0) as i64, id])? == 0 {
        return Err(rusqlite::Error::QueryReturnedNoRows.into());
    }
    c.execute("DELETE FROM sessions WHERE user_id=?1", [id])?;
    Ok(Json(json!({ "ok": true })))
}

/// Replace a user's API key; the old one stops working at once.
async fn new_api_key(State(db): State<Db>, Path(id): Path<i64>) -> Res {
    let key = new_key();
    let c = db.lock().unwrap();
    if c.execute("UPDATE users SET api_key=?1 WHERE id=?2", params![key, id])? == 0 {
        return Err(rusqlite::Error::QueryReturnedNoRows.into());
    }
    Ok(Json(json!({ "api_key": key })))
}

// ---------- security headers ----------
async fn security_headers(mut res: Response) -> Response {
    let h = res.headers_mut();
    h.insert("x-frame-options", header::HeaderValue::from_static("DENY"));
    h.insert("x-content-type-options", header::HeaderValue::from_static("nosniff"));
    h.insert("referrer-policy", header::HeaderValue::from_static("no-referrer"));
    res
}

// ---------- weekend and seasonal rates ----------
/// Save the price difference for each night from `from` up to (not including) `to`.
/// The newest matching rule wins. Weekend nights are Friday and Saturday.
fn price_nights(c: &Connection, booking: i64, from: &str, to: &str) -> rusqlite::Result<()> {
    c.execute(
        "WITH RECURSIVE n(d) AS (SELECT ?2 UNION ALL SELECT date(d,'+1 day') FROM n WHERE date(d,'+1 day') < ?3)
         INSERT OR REPLACE INTO night_adjustments(booking_id,night,delta_cents)
         SELECT b.id, n.d, b.rate_cents * r.percent / 100 FROM n
           JOIN bookings b ON b.id=?1
           JOIN rate_rules r ON r.id=(SELECT id FROM rate_rules x WHERE n.d BETWEEN x.start_date AND x.end_date
                AND (x.weekends_only=0 OR strftime('%w', n.d) IN ('5','6')) ORDER BY x.id DESC LIMIT 1)",
        params![booking, from, to],
    )?;
    Ok(())
}

#[derive(Deserialize)]
struct NewRate { name: String, percent: i64, start_date: String, end_date: String, weekends_only: Option<i64> }

async fn create_rate(State(db): State<Db>, Json(b): Json<NewRate>) -> Res {
    let c = db.lock().unwrap();
    let dates: bool = c.query_row("SELECT COALESCE(date(?1)=?1 AND date(?2)=?2 AND ?1<=?2, 0)",
        params![b.start_date, b.end_date], |r| r.get(0))?;
    if b.name.trim().is_empty() || !(-90..=300).contains(&b.percent) || !dates {
        return Err(bad("need a name, a percent from -90 to 300, and dates (YYYY-MM-DD) in order"));
    }
    c.execute("INSERT INTO rate_rules(name,percent,start_date,end_date,weekends_only) VALUES(?1,?2,?3,?4,?5)",
        params![b.name.trim(), b.percent, b.start_date, b.end_date, (b.weekends_only.unwrap_or(0) != 0) as i64])?;
    Ok(Json(json!({ "id": c.last_insert_rowid() })))
}

async fn list_rates(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    Ok(Json(json!(rows(&c, "SELECT * FROM rate_rules ORDER BY id DESC", &[])?)))
}

async fn delete_rate(State(db): State<Db>, Path(id): Path<i64>) -> Res {
    let c = db.lock().unwrap();
    if c.execute("DELETE FROM rate_rules WHERE id=?1", [id])? == 0 {
        return Err(rusqlite::Error::QueryReturnedNoRows.into());
    }
    Ok(Json(json!({ "ok": true })))
}

// ---------- refunds (records money already returned; sends nothing) ----------
#[derive(Deserialize)]
struct NewRefund { booking_id: Option<i64>, order_id: Option<i64>, amount_cents: i64, method: String, reason: String, reference: Option<String> }

async fn create_refund(State(db): State<Db>, Json(b): Json<NewRefund>) -> Res {
    if b.booking_id.is_some() == b.order_id.is_some() { return Err(bad("provide exactly one of booking_id or order_id")); }
    if !["cash", "card", "mpesa"].contains(&b.method.as_str()) { return Err(bad("method must be cash, card or mpesa")); }
    if b.amount_cents <= 0 || b.reason.trim().is_empty() { return Err(bad("a positive amount and a reason are required")); }
    let c = db.lock().unwrap();
    let held: i64 = c.query_row(
        "SELECT COALESCE(SUM(amount_cents),0) FROM ledger WHERE booking_id IS ?1 AND order_id IS ?2",
        params![b.booking_id, b.order_id], |r| r.get(0))?;
    if b.amount_cents > held { return Err(bad("refund is more than the money received")); }
    c.execute("INSERT INTO refunds(booking_id,order_id,amount_cents,method,reason,reference) VALUES(?1,?2,?3,?4,?5,?6)",
        params![b.booking_id, b.order_id, b.amount_cents, b.method, b.reason.trim(), b.reference])?;
    Ok(Json(json!({ "id": c.last_insert_rowid() })))
}

async fn list_refunds(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    Ok(Json(json!(rows(&c, "SELECT * FROM refunds ORDER BY id DESC", &[])?)))
}

// ---------- daily cash-up ----------
#[derive(Deserialize)]
struct Day { date: String }

async fn cashup(State(db): State<Db>, Query(q): Query<Day>) -> Res {
    let c = db.lock().unwrap();
    let tz = tz_mod();
    let methods = rows(&c,
        "SELECT method, SUM(MAX(amount_cents,0)) AS received_cents, SUM(MAX(-amount_cents,0)) AS refunded_cents,
                SUM(amount_cents) AS net_cents
         FROM ledger WHERE date(created_at, ?2)=?1 GROUP BY method ORDER BY method", &[&q.date, &tz])?;
    let cash: i64 = c.query_row("SELECT COALESCE(SUM(amount_cents),0) FROM ledger WHERE method='cash' AND date(created_at, ?2)=?1",
        params![q.date, tz], |r| r.get(0))?;
    let spent: i64 = c.query_row("SELECT COALESCE(SUM(amount_cents),0) FROM expenses WHERE payment_method='cash' AND expense_date=?1",
        [&q.date], |r| r.get(0))?;
    Ok(Json(json!({ "date": q.date, "by_method": methods, "cash_expenses_cents": spent,
        "expected_cash_in_till_cents": cash - spent })))
}

// ---------- bookings ----------
#[derive(Deserialize)]
struct NewBooking { guest_id: i64, room_id: i64, check_in: String, check_out: String }

async fn create_booking(State(db): State<Db>, Json(b): Json<NewBooking>) -> Res {
    let c = db.lock().unwrap();
    let valid: bool = c.query_row("SELECT COALESCE(date(?1)=?1 AND date(?2)=?2 AND ?1<?2, 0)",
        params![b.check_in, b.check_out], |r| r.get(0))?;
    if !valid {
        return Err(bad("check_out must be after check_in (YYYY-MM-DD)"));
    }
    let clash: i64 = c.query_row(
        "SELECT COUNT(*) FROM bookings
         WHERE room_id=?1 AND status IN ('reserved','checked_in')
           AND check_in < ?3 AND check_out > ?2",
        params![b.room_id, b.check_in, b.check_out],
        |r| r.get(0),
    )?;
    if clash > 0 {
        return Err(AppError(StatusCode::CONFLICT, "room is not available for those dates".into()));
    }
    c.execute(
        "INSERT INTO bookings(guest_id,room_id,check_in,check_out) VALUES(?1,?2,?3,?4)",
        params![b.guest_id, b.room_id, b.check_in, b.check_out],
    )?;
    let id = c.last_insert_rowid();
    price_nights(&c, id, &b.check_in, &b.check_out)?;
    Ok(Json(json!({ "id": id })))
}

async fn list_bookings(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    let sql = "SELECT b.id, g.name AS guest, g.phone, r.number AS room, r.kind AS room_type,
                      b.rate_cents, b.check_in, b.check_out,
                      CAST(julianday(b.check_out)-julianday(b.check_in) AS INTEGER) AS nights,
                      b.status
               FROM bookings b JOIN guests g ON g.id=b.guest_id JOIN rooms r ON r.id=b.room_id
               ORDER BY CASE b.status WHEN 'checked_in' THEN 0 WHEN 'reserved' THEN 1 ELSE 2 END,
                        b.check_in, r.number";
    Ok(Json(json!(rows(&c, sql, &[])?)))
}

async fn check_in(State(db): State<Db>, Path(id): Path<i64>) -> Res {
    let c = db.lock().unwrap();
    if status_of(&c, "bookings", id)? != "reserved" {
        return Err(bad("booking is not in 'reserved' status"));
    }
    let room: String = c.query_row(
        "SELECT r.status FROM rooms r JOIN bookings b ON b.room_id=r.id WHERE b.id=?1", [id], |r| r.get(0))?;
    if room != "available" {
        return Err(bad("the room is not free and clean"));
    }
    c.execute("UPDATE bookings SET status='checked_in' WHERE id=?1", [id])?;
    c.execute(
        "UPDATE rooms SET status='occupied' WHERE id=(SELECT room_id FROM bookings WHERE id=?1)",
        [id],
    )?;
    Ok(Json(json!({ "ok": true })))
}

/// A checked-in guest still here after the booked check-out date pays for each
/// extra night at the agreed rate, plus any rate rules. Returns the extra nights.
/// Leaving later on the check-out day itself is not charged.
fn bill_overstay(c: &Connection, id: i64) -> rusqlite::Result<i64> {
    let (status, out, today, extra): (String, String, String, i64) = c.query_row(
        "SELECT status, check_out, date('now', ?2), CAST(julianday(date('now', ?2)) - julianday(check_out) AS INTEGER)
         FROM bookings WHERE id=?1", params![id, tz_mod()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    if status != "checked_in" || extra <= 0 { return Ok(0); }
    price_nights(c, id, &out, &today)?;
    c.execute("UPDATE bookings SET check_out=?1 WHERE id=?2", params![today, id])?;
    Ok(extra)
}

async fn check_out(State(db): State<Db>, Path(id): Path<i64>) -> Res {
    let c = db.lock().unwrap();
    if status_of(&c, "bookings", id)? != "checked_in" {
        return Err(bad("booking is not 'checked_in'"));
    }
    let tx = c.unchecked_transaction()?;
    let overstay = bill_overstay(&tx, id)?;
    let open: i64 = c.query_row(
        "SELECT COUNT(*) FROM orders WHERE booking_id=?1 AND status='open'",
        [id],
        |r| r.get(0),
    )?;
    if open > 0 {
        // Room-charged orders are settled on the invoice; close them out here.
        c.execute("UPDATE orders SET status='room_charged' WHERE booking_id=?1 AND status='open'", [id])?;
    }
    c.execute("UPDATE bookings SET status='checked_out' WHERE id=?1", [id])?;
    c.execute(
        "UPDATE rooms SET status='cleaning' WHERE id=(SELECT room_id FROM bookings WHERE id=?1)",
        [id],
    )?;
    c.execute(
        "INSERT INTO housekeeping_tasks(room_id) SELECT room_id FROM bookings WHERE id=?1",
        [id],
    )?;
    tx.commit()?;
    Ok(Json(json!({ "ok": true, "overstay_nights": overstay })))
}

async fn cancel_booking(State(db): State<Db>, Path(id): Path<i64>) -> Res {
    let c = db.lock().unwrap();
    let n = c.execute("UPDATE bookings SET status='cancelled' WHERE id=?1 AND status='reserved'", [id])?;
    if n == 0 { return Err(bad("only 'reserved' bookings can be cancelled")); }
    Ok(Json(json!({ "ok": true })))
}

/// Room nights + every restaurant order charged to the stay.
async fn invoice(State(db): State<Db>, Path(id): Path<i64>) -> Res {
    let c = db.lock().unwrap();
    // Preview any overstay; never committed, so the guest stays listed as overdue.
    let preview = c.unchecked_transaction()?;
    let overstay = bill_overstay(&preview, id)?;
    let (nights, rate, adjust): (i64, i64, i64) = c.query_row(
        "SELECT MAX(1, CAST(julianday(b.check_out) - julianday(b.check_in) AS INTEGER)), b.rate_cents, (SELECT COALESCE(SUM(a.delta_cents),0) FROM night_adjustments a WHERE a.booking_id=b.id AND a.night>=b.check_in AND a.night<b.check_out)
         FROM bookings b JOIN rooms r ON r.id=b.room_id WHERE b.id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let items = rows(
        &c,
        "SELECT o.id AS order_id, m.name, oi.qty, oi.unit_price_cents,
                oi.qty * oi.unit_price_cents AS line_cents
         FROM orders o JOIN order_items oi ON oi.order_id=o.id
         JOIN menu_items m ON m.id=oi.menu_item_id
         WHERE o.booking_id=?1",
        &[&id],
    )?;
    let restaurant: i64 = items.iter().filter_map(|i| i["line_cents"].as_i64()).sum();
    let room_total = nights * rate + adjust;
    let paid: i64 = c.query_row(
        "SELECT COALESCE(SUM(amount_cents),0) FROM ledger WHERE booking_id=?1",
        [id],
        |r| r.get(0),
    )?;
    let (vat_pct, vat) = vat_included(room_total + restaurant);
    let stay = rows(
        &c,
        "SELECT g.name AS guest, r.number AS room, b.check_in, b.check_out
         FROM bookings b JOIN guests g ON g.id=b.guest_id JOIN rooms r ON r.id=b.room_id WHERE b.id=?1",
        &[&id],
    )?;
    Ok(Json(json!({
        "hotel_name": hotel_name(),
        "stay": stay.into_iter().next(),
        "vat_pct": vat_pct,
        "vat_included_cents": vat,
        "booking_id": id,
        "nights": nights,
        "overstay_nights": overstay,
        "room_rate_cents": rate,
        "rate_adjustment_cents": adjust,
        "room_total_cents": room_total,
        "restaurant_items": items,
        "restaurant_total_cents": restaurant,
        "grand_total_cents": room_total + restaurant,
        "paid_cents": paid,
        "balance_due_cents": room_total + restaurant - paid
    })))
}

// ---------- menu ----------
#[derive(Deserialize)]
struct NewItem { name: String, category: String, price_cents: i64 }

async fn create_item(State(db): State<Db>, Json(b): Json<NewItem>) -> Res {
    let c = db.lock().unwrap();
    c.execute(
        "INSERT INTO menu_items(name,category,price_cents) VALUES(?1,?2,?3)",
        params![b.name, b.category, b.price_cents],
    )?;
    Ok(Json(json!({ "id": c.last_insert_rowid() })))
}

async fn list_menu(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    Ok(Json(json!(rows(&c, "SELECT * FROM menu_items WHERE active=1 ORDER BY category,name", &[])?)))
}

// ---------- orders ----------
#[derive(Deserialize)]
struct NewOrder { booking_id: Option<i64>, table_no: Option<String> }

async fn create_order(State(db): State<Db>, Json(b): Json<NewOrder>) -> Res {
    if b.booking_id.is_none() && b.table_no.is_none() {
        return Err(bad("provide booking_id (room charge) or table_no (walk-in)"));
    }
    let c = db.lock().unwrap();
    if let Some(bid) = b.booking_id {
        if status_of(&c, "bookings", bid)? != "checked_in" {
            return Err(bad("booking must be checked in to charge to a room"));
        }
    }
    c.execute("INSERT INTO orders(booking_id,table_no) VALUES(?1,?2)", params![b.booking_id, b.table_no])?;
    Ok(Json(json!({ "id": c.last_insert_rowid() })))
}

#[derive(Deserialize)]
struct AddItem { menu_item_id: i64, qty: i64 }

async fn add_order_item(State(db): State<Db>, Path(id): Path<i64>, Json(b): Json<AddItem>) -> Res {
    if b.qty <= 0 { return Err(bad("qty must be positive")); }
    let c = db.lock().unwrap();
    if status_of(&c, "orders", id)? != "open" {
        return Err(bad("order is not open"));
    }
    let price: i64 = c.query_row(
        "SELECT price_cents FROM menu_items WHERE id=?1 AND active=1",
        [b.menu_item_id],
        |r| r.get(0),
    )?;
    let need = rows(
        &c,
        "SELECT stock_item_id, qty_per_unit FROM recipes WHERE menu_item_id=?1",
        &[&b.menu_item_id],
    )?;
    for n in &need {
        let sid = n["stock_item_id"].as_i64().unwrap_or(0);
        let per = n["qty_per_unit"].as_f64().unwrap_or(0.0);
        let have: f64 = c.query_row("SELECT qty FROM stock_items WHERE id=?1", [sid], |r| r.get(0))?;
        if have < per * b.qty as f64 {
            return Err(AppError(StatusCode::CONFLICT, "insufficient stock for this item".into()));
        }
    }
    for n in &need {
        let sid = n["stock_item_id"].as_i64().unwrap_or(0);
        let per = n["qty_per_unit"].as_f64().unwrap_or(0.0);
        c.execute("UPDATE stock_items SET qty = qty - ?1 WHERE id=?2", params![per * b.qty as f64, sid])?;
    }
    c.execute(
        "INSERT INTO order_items(order_id,menu_item_id,qty,unit_price_cents) VALUES(?1,?2,?3,?4)",
        params![id, b.menu_item_id, b.qty, price],
    )?;
    let item_id = c.last_insert_rowid();
    c.execute(
        "INSERT INTO kitchen_tickets(order_id,status) VALUES(?1,'new')
         ON CONFLICT(order_id) DO UPDATE SET status='new', updated_at=CURRENT_TIMESTAMP",
        [id],
    )?;
    Ok(Json(json!({ "id": item_id })))
}

async fn get_order(State(db): State<Db>, Path(id): Path<i64>) -> Res {
    let c = db.lock().unwrap();
    let order = rows(&c, "SELECT * FROM orders WHERE id=?1", &[&id])?
        .into_iter().next().ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let items = rows(
        &c,
        "SELECT oi.id AS item_id, m.name, oi.qty, oi.unit_price_cents, oi.qty*oi.unit_price_cents AS line_cents
         FROM order_items oi JOIN menu_items m ON m.id=oi.menu_item_id WHERE oi.order_id=?1",
        &[&id],
    )?;
    let total: i64 = items.iter().filter_map(|i| i["line_cents"].as_i64()).sum();
    let (vat_pct, vat) = vat_included(total);
    Ok(Json(json!({
        "hotel_name": hotel_name(), "order": order, "items": items, "total_cents": total,
        "vat_pct": vat_pct, "vat_included_cents": vat
    })))
}

/// Pay a walk-in table order. Room-charged orders are settled via the invoice.
async fn pay_order(State(db): State<Db>, Path(id): Path<i64>) -> Res {
    let c = db.lock().unwrap();
    let booking: Option<i64> = c.query_row("SELECT booking_id FROM orders WHERE id=?1", [id], |r| r.get(0))?;
    if booking.is_some() {
        return Err(bad("room-charged orders are settled on the booking invoice"));
    }
    // Never close an order as paid unless the money is in the ledger.
    let due: i64 = c.query_row(
        "SELECT (SELECT COALESCE(SUM(qty*unit_price_cents),0) FROM order_items WHERE order_id=?1)
              - (SELECT COALESCE(SUM(amount_cents),0) FROM ledger WHERE order_id=?1)", [id], |r| r.get(0))?;
    if due > 0 {
        return Err(bad("record the payment first; the order closes once it is paid in full"));
    }
    let n = c.execute("UPDATE orders SET status='paid' WHERE id=?1 AND status='open'", [id])?;
    if n == 0 { return Err(bad("order is not open")); }
    Ok(Json(json!({ "ok": true })))
}

// ---------- dashboard ----------
async fn dashboard(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    let count = |sql: &str| -> rusqlite::Result<i64> { c.query_row(sql, [], |r| r.get(0)) };
    let today: String = c.query_row("SELECT date('now', ?1)", [tz_mod()], |r| r.get(0))?;
    let rooms_total = count("SELECT COUNT(*) FROM rooms")?;
    let rooms_occupied = count("SELECT COUNT(*) FROM rooms WHERE status='occupied'")?;
    let arrivals_today = c.query_row(
        "SELECT COUNT(*) FROM bookings WHERE status='reserved' AND check_in=?1", [&today], |r| r.get::<_,i64>(0))?;
    let departures_today = c.query_row(
        "SELECT COUNT(*) FROM bookings WHERE status='checked_in' AND check_out=?1", [&today], |r| r.get::<_,i64>(0))?;
    let overdue_departures = c.query_row(
        "SELECT COUNT(*) FROM bookings WHERE status='checked_in' AND check_out<?1", [&today], |r| r.get::<_,i64>(0))?;
    let in_house = c.query_row(
        "SELECT COUNT(*) FROM bookings WHERE status='checked_in' AND check_in<=?1 AND check_out>?1", [&today], |r| r.get::<_,i64>(0))?;
    let revenue_today: i64 = c.query_row(
        "SELECT COALESCE(SUM(amount_cents),0) FROM ledger WHERE date(created_at, ?1)=?2",
        params![tz_mod(),today], |r| r.get(0))?;
    let expenses_today: i64 = c.query_row(
        "SELECT COALESCE(SUM(amount_cents),0) FROM expenses WHERE expense_date=?1", [&today], |r| r.get(0))?;
    let paid_restaurant_cents = count(
        "SELECT COALESCE(SUM(oi.qty*oi.unit_price_cents),0) FROM orders o
         JOIN order_items oi ON oi.order_id=o.id WHERE o.status='paid'")?;
    Ok(Json(json!({
        "date": today,
        "rooms_total": rooms_total,
        "rooms_occupied": rooms_occupied,
        "rooms_available": count("SELECT COUNT(*) FROM rooms WHERE status='available'")?,
        "rooms_cleaning": count("SELECT COUNT(*) FROM rooms WHERE status='cleaning'")?,
        "occupancy_pct": if rooms_total>0 {(rooms_occupied as f64/rooms_total as f64*100.0).round()} else {0.0},
        "in_house": in_house,
        "arrivals_today": arrivals_today,
        "departures_today": departures_today,
        "overdue_departures": overdue_departures,
        "open_orders": count("SELECT COUNT(*) FROM orders WHERE status='open'")?,
        "pending_housekeeping": count("SELECT COUNT(*) FROM housekeeping_tasks WHERE status='pending'")?,
        "payments_today_cents": revenue_today,
        "expenses_today_cents": expenses_today,
        "net_cash_today_cents": revenue_today-expenses_today,
        "paid_restaurant_cents": paid_restaurant_cents
    })))
}

// ---------- passwords and sessions ----------
fn hash_pw(p: &str) -> String {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default().hash_password(p.as_bytes(), &salt).expect("hash").to_string()
}

fn verify_pw(p: &str, hash: &str) -> bool {
    PasswordHash::new(hash)
        .map(|h| Argon2::default().verify_password(p.as_bytes(), &h).is_ok())
        .unwrap_or(false)
}

#[derive(Deserialize)]
struct Login { name: String, password: String }

/// Public. Returns a 12-hour session token to send as the x-api-key header.
/// The caller's address as added by our own reverse proxy. Only trusted when TRUST_PROXY=1.
fn source_of(headers: &HeaderMap) -> String {
    if std::env::var("TRUST_PROXY").as_deref() != Ok("1") { return String::new(); }
    headers.get("x-forwarded-for").and_then(|v| v.to_str().ok())
        .and_then(|v| v.rsplit(',').next()).unwrap_or("").trim().to_string()
}

async fn login(State(db): State<Db>, headers: HeaderMap, Json(b): Json<Login>) -> Res {
    let source = source_of(&headers);
    {
        let c = db.lock().unwrap();
        let (here, total): (i64, i64) = c.query_row(
            "SELECT COALESCE(SUM(source=?2),0), COUNT(*) FROM login_failures WHERE name=?1 AND at > datetime('now','-15 minutes')",
            params![b.name, source],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if here >= 5 || total >= 50 {
            return Err(AppError(
                StatusCode::TOO_MANY_REQUESTS,
                "too many failed attempts; try again in 15 minutes".into(),
            ));
        }
        c.execute("INSERT INTO login_failures(name,source) VALUES(?1,?2)", params![b.name, source])?;
    }
    let found: Option<(i64, String, String)> = {
        let c = db.lock().unwrap();
        c.query_row(
            "SELECT u.id, u.role, cr.password_hash FROM users u
             JOIN credentials cr ON cr.user_id=u.id WHERE u.name=?1 AND u.active=1",
            [&b.name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok()
    };
    // Hash check runs outside the database lock so logins never stall other requests.
    match found {
        Some((id, role, hash)) if verify_pw(&b.password, &hash) => {
            let token = new_key();
            let c = db.lock().unwrap();
            c.execute("DELETE FROM sessions WHERE expires_at <= datetime('now')", [])?;
            c.execute(
                "INSERT INTO sessions(token,user_id,expires_at) VALUES(?1,?2,datetime('now','+12 hours'))",
                params![token, id],
            )?;
            c.execute("DELETE FROM login_failures WHERE name=?1 AND source=?2", params![b.name, source])?;
            Ok(Json(json!({ "token": token, "role": role })))
        }
        _ => {
            Err(AppError(StatusCode::UNAUTHORIZED, "invalid name or password".into()))
        }
    }
}

// ---------- auth (x-api-key header, role based) ----------
fn new_key() -> String {
    format!("{:032x}", rand::random::<u128>())
}

async fn auth(State(db): State<Db>, req: Request, next: Next) -> Result<Response, AppError> {
    if req.uri().path() == "/"
        || req.uri().path() == "/login"
        || req.uri().path() == "/health"
        || req.uri().path().starts_with("/card/callback/")
        || req.uri().path().starts_with("/mpesa/callback/")
    {
        return Ok(next.run(req).await); // the UI shell is public; its API calls are not
    }
    let key = req.headers().get("x-api-key").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let (role, who): (String, String) = {
        let c = db.lock().unwrap();
        c.query_row(
            "SELECT role, name FROM users WHERE api_key=?1 AND active=1
             UNION SELECT u.role, u.name FROM sessions s JOIN users u ON u.id=s.user_id
               WHERE s.token=?1 AND s.expires_at > datetime('now') AND u.active=1",
            [&key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
            .map_err(|_| AppError(StatusCode::UNAUTHORIZED, "missing or invalid x-api-key".into()))?
    };
    let path = req.uri().path().to_string();
    let starts = |ps: &[&str]| ps.iter().any(|p| path.starts_with(p));
    let allowed = path == "/me" || match role.as_str() {
        "admin" => true,
        "kitchen" => starts(&["/kitchen"]),
        "housekeeping" => {
            starts(&["/housekeeping"]) || (starts(&["/rooms"]) && req.method() == Method::GET)
        }
        "front_desk" => starts(&["/rooms", "/guests", "/bookings", "/dashboard", "/payments", "/mpesa", "/availability", "/chart", "/today", "/card"]),
        "waiter" => starts(&["/orders", "/payments", "/mpesa", "/card", "/kitchen"]) || (starts(&["/menu"]) && req.method() == Method::GET),
        _ => false,
    };
    // Changing a room's details or price is for admins only.
    let room_edit = req.method() == Method::POST && path.starts_with("/rooms/") && !path.ends_with("/ready");
    let room_add = req.method() == Method::POST && path == "/rooms";
    let money_list = req.method() == Method::GET && ["/payments", "/mpesa", "/card"].iter().any(|p| path.starts_with(p));
    if !allowed || ((room_edit || room_add) && role != "admin") || (money_list && role == "waiter") {
        return Err(AppError(StatusCode::FORBIDDEN, format!("role '{role}' cannot access {path}")));
    }
    let method = req.method().clone();
    let res = next.run(req).await;
    if method != Method::GET {
        // Audit trail: who changed what, and whether it succeeded.
        if let Ok(c) = db.lock() {
            let _ = c.execute(
                "INSERT INTO audit_log(user,role,method,path,status) VALUES(?1,?2,?3,?4,?5)",
                params![who, role, method.as_str(), path, res.status().as_u16()],
            );
        }
    }
    Ok(res)
}

#[derive(Deserialize)]
struct NewUser { name: String, role: String, password: Option<String> }

async fn create_user(State(db): State<Db>, Json(b): Json<NewUser>) -> Res {
    if !["admin", "front_desk", "waiter", "housekeeping", "kitchen"].contains(&b.role.as_str()) {
        return Err(bad("role must be admin, front_desk, waiter, housekeeping or kitchen"));
    }
    if let Some(pw) = &b.password {
        if pw.len() < 8 { return Err(bad("password must be at least 8 characters")); }
    }
    let key = new_key();
    let c = db.lock().unwrap();
    let taken: i64 = c.query_row("SELECT COUNT(*) FROM users WHERE name=?1", [&b.name], |r| r.get(0))?;
    if taken > 0 { return Err(AppError(StatusCode::CONFLICT, "that user name is taken".into())); }
    c.execute("INSERT INTO users(name,role,api_key) VALUES(?1,?2,?3)", params![b.name, b.role, key])?;
    let id = c.last_insert_rowid();
    if let Some(pw) = &b.password {
        c.execute("INSERT INTO credentials(user_id,password_hash) VALUES(?1,?2)", params![id, hash_pw(pw)])?;
    }
    Ok(Json(json!({ "id": id, "api_key": key })))
}

async fn list_users(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    Ok(Json(json!(rows(&c, "SELECT id, name, role, active FROM users", &[])?)))
}

#[derive(Deserialize)]
struct SetPassword { password: String }

async fn set_password(State(db): State<Db>, Path(id): Path<i64>, Json(b): Json<SetPassword>) -> Res {
    if b.password.len() < 8 { return Err(bad("password must be at least 8 characters")); }
    let c = db.lock().unwrap();
    let exists: i64 = c.query_row("SELECT COUNT(*) FROM users WHERE id=?1", [id], |r| r.get(0))?;
    if exists == 0 { return Err(rusqlite::Error::QueryReturnedNoRows.into()); }
    c.execute(
        "INSERT OR REPLACE INTO credentials(user_id,password_hash) VALUES(?1,?2)",
        params![id, hash_pw(&b.password)],
    )?;
    c.execute("DELETE FROM sessions WHERE user_id=?1", [id])?; // force re-login everywhere
    Ok(Json(json!({ "ok": true })))
}

// ---------- inventory ----------
#[derive(Deserialize)]
struct NewStock { name: String, unit: String, qty: f64, reorder_level: f64 }

async fn create_stock(State(db): State<Db>, Json(b): Json<NewStock>) -> Res {
    let c = db.lock().unwrap();
    c.execute(
        "INSERT INTO stock_items(name,unit,qty,reorder_level) VALUES(?1,?2,?3,?4)",
        params![b.name, b.unit, b.qty, b.reorder_level],
    )?;
    Ok(Json(json!({ "id": c.last_insert_rowid() })))
}

async fn list_stock(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    Ok(Json(json!(rows(
        &c,
        "SELECT *, (qty <= reorder_level) AS low FROM stock_items ORDER BY name",
        &[]
    )?)))
}

#[derive(Deserialize)]
struct Restock { qty: f64 }

async fn restock(State(db): State<Db>, Path(id): Path<i64>, Json(b): Json<Restock>) -> Res {
    if b.qty <= 0.0 { return Err(bad("qty must be positive")); }
    let c = db.lock().unwrap();
    let n = c.execute("UPDATE stock_items SET qty = qty + ?1 WHERE id=?2", params![b.qty, id])?;
    if n == 0 { return Err(rusqlite::Error::QueryReturnedNoRows.into()); }
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct RecipeLine { stock_item_id: i64, qty_per_unit: f64 }

/// Link a menu item to the stock it consumes per portion.
async fn set_recipe(State(db): State<Db>, Path(id): Path<i64>, Json(b): Json<RecipeLine>) -> Res {
    let c = db.lock().unwrap();
    c.execute(
        "INSERT OR REPLACE INTO recipes(menu_item_id,stock_item_id,qty_per_unit) VALUES(?1,?2,?3)",
        params![id, b.stock_item_id, b.qty_per_unit],
    )?;
    Ok(Json(json!({ "ok": true })))
}

// ---------- staff ----------
#[derive(Deserialize)]
struct NewStaff { name: String, role: String, phone: Option<String> }

async fn create_staff(State(db): State<Db>, Json(b): Json<NewStaff>) -> Res {
    let c = db.lock().unwrap();
    c.execute("INSERT INTO staff(name,role,phone) VALUES(?1,?2,?3)", params![b.name, b.role, b.phone])?;
    Ok(Json(json!({ "id": c.last_insert_rowid() })))
}

async fn list_staff(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    Ok(Json(json!(rows(&c, "SELECT * FROM staff WHERE active=1 ORDER BY name", &[])?)))
}

// ---------- expenses ----------
#[derive(Deserialize)]
struct NewExpense { category: String, description: String, amount_cents: i64, expense_date: Option<String>, payment_method: Option<String> }
async fn create_expense(State(db): State<Db>, Json(b): Json<NewExpense>) -> Res {
    let category=b.category.trim(); let description=b.description.trim();
    if category.is_empty() || description.is_empty() { return Err(bad("category and description are required")); }
    if b.amount_cents<=0 { return Err(bad("amount_cents must be positive")); }
    let date=match b.expense_date { Some(d)=>d, None=>{ let tz=tz_mod(); let c=db.lock().unwrap(); c.query_row("SELECT date('now', ?1)",[&tz],|r|r.get::<_,String>(0))? } };
    let method=b.payment_method.unwrap_or_else(||"cash".into());
    if !["cash","mpesa","card","bank_transfer"].contains(&method.as_str()) { return Err(bad("payment_method must be cash, mpesa, card or bank_transfer")); }
    let c=db.lock().unwrap();
    let valid:Option<String>=c.query_row("SELECT date(?1)",[&date],|r|r.get(0))?;
    if valid.as_deref()!=Some(date.as_str()) { return Err(bad("expense_date must be YYYY-MM-DD")); }
    c.execute("INSERT INTO expenses(category,description,amount_cents,expense_date,payment_method) VALUES(?1,?2,?3,?4,?5)",params![category,description,b.amount_cents,date,method])?;
    Ok(Json(json!({"id":c.last_insert_rowid()})))
}
async fn list_expenses(State(db): State<Db>) -> Res {
    let c=db.lock().unwrap();
    Ok(Json(json!(rows(&c,"SELECT id,expense_date,category,description,amount_cents,payment_method,created_at FROM expenses ORDER BY expense_date DESC,id DESC",&[])?)))
}

// ---------- reports ----------
async fn revenue_report(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    let room: i64 = c.query_row(
        "SELECT COALESCE(SUM(MAX(1, CAST(julianday(b.check_out)-julianday(b.check_in) AS INTEGER)) * b.rate_cents + (SELECT COALESCE(SUM(a.delta_cents),0) FROM night_adjustments a WHERE a.booking_id=b.id AND a.night>=b.check_in AND a.night<b.check_out)),0)
         FROM bookings b JOIN rooms r ON r.id=b.room_id WHERE b.status='checked_out'",
        [],
        |r| r.get(0),
    )?;
    let food: i64 = c.query_row(
        "SELECT COALESCE(SUM(oi.qty*oi.unit_price_cents),0) FROM orders o
         JOIN order_items oi ON oi.order_id=o.id WHERE o.status IN ('paid','room_charged')",
        [],
        |r| r.get(0),
    )?;
    let expenses: i64 = c.query_row("SELECT COALESCE(SUM(amount_cents),0) FROM expenses", [], |r| r.get(0))?;
    let low = rows(&c, "SELECT name, qty, unit, reorder_level FROM stock_items WHERE qty <= reorder_level", &[])?;
    let top = rows(
        &c,
        "SELECT m.name, SUM(oi.qty) AS sold FROM order_items oi
         JOIN menu_items m ON m.id=oi.menu_item_id GROUP BY m.id ORDER BY sold DESC LIMIT 5",
        &[],
    )?;
    Ok(Json(json!({
        "room_revenue_cents": room,
        "restaurant_revenue_cents": food,
        "total_revenue_cents": room + food,
        "total_expenses_cents": expenses,
        "net_after_expenses_cents": room + food - expenses,
        "top_menu_items": top,
        "low_stock": low
    })))
}

// ---------- housekeeping ----------
async fn list_tasks(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    let sql = "SELECT t.id, r.number AS room, t.status, COALESCE(s.name,'') AS assigned, t.created_at
               FROM housekeeping_tasks t JOIN rooms r ON r.id=t.room_id
               LEFT JOIN staff s ON s.id=t.staff_id
               ORDER BY t.status='done', t.id DESC";
    Ok(Json(json!(rows(&c, sql, &[])?)))
}

#[derive(Deserialize)]
struct Assign { staff_id: i64 }

async fn assign_task(State(db): State<Db>, Path(id): Path<i64>, Json(b): Json<Assign>) -> Res {
    let c = db.lock().unwrap();
    let n = c.execute(
        "UPDATE housekeeping_tasks SET staff_id=?1 WHERE id=?2 AND status='pending'",
        params![b.staff_id, id],
    )?;
    if n == 0 { return Err(bad("task not found or already done")); }
    Ok(Json(json!({ "ok": true })))
}

/// Finishing a task releases the room back to available.
async fn finish_task(State(db): State<Db>, Path(id): Path<i64>) -> Res {
    let c = db.lock().unwrap();
    let n = c.execute("UPDATE housekeeping_tasks SET status='done' WHERE id=?1 AND status='pending'", [id])?;
    if n == 0 { return Err(bad("task not found or already done")); }
    c.execute(
        "UPDATE rooms SET status='available'
         WHERE status='cleaning' AND id=(SELECT room_id FROM housekeeping_tasks WHERE id=?1)",
        [id],
    )?;
    Ok(Json(json!({ "ok": true })))
}

// ---------- shifts ----------
#[derive(Deserialize)]
struct NewShift { staff_id: i64, day: String, start: String, end: String }

async fn create_shift(State(db): State<Db>, Json(b): Json<NewShift>) -> Res {
    let c = db.lock().unwrap();
    c.execute(
        "INSERT INTO shifts(staff_id,day,start,\"end\") VALUES(?1,?2,?3,?4)",
        params![b.staff_id, b.day, b.start, b.end],
    )?;
    Ok(Json(json!({ "id": c.last_insert_rowid() })))
}

async fn list_shifts(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    let sql = "SELECT sh.id, s.name, s.role, sh.day, sh.start, sh.\"end\" AS end
               FROM shifts sh JOIN staff s ON s.id=sh.staff_id ORDER BY sh.day, sh.start";
    Ok(Json(json!(rows(&c, sql, &[])?)))
}

// ---------- payments (cash / card / M-Pesa ledger) ----------
#[derive(Deserialize)]
struct NewPayment {
    booking_id: Option<i64>,
    order_id: Option<i64>,
    amount_cents: i64,
    method: String,
    reference: Option<String>,
}

/// Records a payment taken against a booking or a walk-in order.
/// Card and M-Pesa need the receipt / transaction code as the reference.
async fn record_payment(State(db): State<Db>, Json(b): Json<NewPayment>) -> Res {
    if !["cash", "card", "mpesa"].contains(&b.method.as_str()) {
        return Err(bad("method must be cash, card or mpesa"));
    }
    if b.amount_cents <= 0 { return Err(bad("amount_cents must be positive")); }
    if b.booking_id.is_some() == b.order_id.is_some() {
        return Err(bad("provide exactly one of booking_id or order_id"));
    }
    if b.method != "cash" && b.reference.as_deref().unwrap_or("").is_empty() {
        return Err(bad("card and mpesa payments need a reference (receipt or transaction code)"));
    }
    let c = db.lock().unwrap();
    let tx = c.unchecked_transaction()?;
    let id = insert_payment(&tx, &b)?;
    tx.commit()?;
    Ok(Json(json!({ "id": id })))
}

/// Writes a payment and closes a fully paid table order. Call inside a transaction.
fn insert_payment(c: &Connection, b: &NewPayment) -> rusqlite::Result<i64> {
    c.execute(
        "INSERT INTO payments(booking_id,order_id,amount_cents,method,reference) VALUES(?1,?2,?3,?4,?5)",
        params![b.booking_id, b.order_id, b.amount_cents, b.method, b.reference],
    )?;
    let id = c.last_insert_rowid();
    if let Some(oid) = b.order_id {
        let total: i64 = c.query_row(
            "SELECT COALESCE(SUM(qty*unit_price_cents),0) FROM order_items WHERE order_id=?1",
            [oid],
            |r| r.get(0),
        )?;
        let paid: i64 = c.query_row(
            "SELECT COALESCE(SUM(amount_cents),0) FROM ledger WHERE order_id=?1",
            [oid],
            |r| r.get(0),
        )?;
        if total > 0 && paid >= total {
            c.execute(
                "UPDATE orders SET status='paid' WHERE id=?1 AND status='open' AND booking_id IS NULL",
                [oid],
            )?;
        }
    }
    Ok(id)
}

async fn list_payments(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    Ok(Json(json!(rows(&c, "SELECT * FROM payments ORDER BY id DESC", &[])?)))
}

// ---------- payroll ----------
#[derive(Deserialize)]
struct Salary { staff_id: i64, monthly_cents: i64 }

async fn set_salary(State(db): State<Db>, Json(b): Json<Salary>) -> Res {
    let c = db.lock().unwrap();
    c.execute(
        "INSERT OR REPLACE INTO salaries(staff_id,monthly_cents) VALUES(?1,?2)",
        params![b.staff_id, b.monthly_cents],
    )?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct RunPayroll { month: String, deduction_pct: Option<f64> }

/// Creates one payslip per active, salaried staff member for the month (YYYY-MM).
/// Running the same month twice never duplicates a payslip.
async fn run_payroll(State(db): State<Db>, Json(b): Json<RunPayroll>) -> Res {
    let pct = b.deduction_pct.unwrap_or(0.0);
    if !(0.0..=100.0).contains(&pct) { return Err(bad("deduction_pct must be 0-100")); }
    if b.month.len() != 7 { return Err(bad("month must look like 2026-12")); }
    let c = db.lock().unwrap();
    let staff = rows(
        &c,
        "SELECT s.id, sa.monthly_cents FROM staff s JOIN salaries sa ON sa.staff_id=s.id WHERE s.active=1",
        &[],
    )?;
    let mut created = 0;
    for s in &staff {
        let gross = s["monthly_cents"].as_i64().unwrap_or(0);
        let ded = (gross as f64 * pct / 100.0).round() as i64;
        created += c.execute(
            "INSERT OR IGNORE INTO payslips(staff_id,month,gross_cents,deductions_cents,net_cents)
             VALUES(?1,?2,?3,?4,?5)",
            params![s["id"].as_i64().unwrap_or(0), b.month, gross, ded, gross - ded],
        )?;
    }
    Ok(Json(json!({ "payslips_created": created })))
}

async fn list_payslips(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    let sql = "SELECT p.id, s.name, p.month, p.gross_cents, p.deductions_cents, p.net_cents
               FROM payslips p JOIN staff s ON s.id=p.staff_id ORDER BY p.month DESC, s.name";
    Ok(Json(json!(rows(&c, sql, &[])?)))
}

// ---------- M-Pesa (Safaricom Daraja STK push) ----------
struct MpesaCfg {
    base: String,
    key: String,
    secret: String,
    shortcode: String,
    passkey: String,
    callback_url: String,
    callback_secret: String,
}

fn mpesa_cfg() -> Result<MpesaCfg, AppError> {
    let get = |k: &str| {
        std::env::var(k).map_err(|_| {
            AppError(StatusCode::SERVICE_UNAVAILABLE, format!("M-Pesa not configured: set {k}"))
        })
    };
    Ok(MpesaCfg {
        base: std::env::var("MPESA_BASE").unwrap_or_else(|_| "https://sandbox.safaricom.co.ke".into()),
        key: get("MPESA_KEY")?,
        secret: get("MPESA_SECRET")?,
        shortcode: get("MPESA_SHORTCODE")?,
        passkey: get("MPESA_PASSKEY")?,
        callback_url: get("MPESA_CALLBACK_URL")?,
        callback_secret: get("MPESA_CALLBACK_SECRET")?,
    })
}

fn upstream(e: impl std::fmt::Display) -> AppError {
    AppError(StatusCode::BAD_GATEWAY, format!("Payment provider request failed: {e}"))
}

/// 0712345678, 712345678, +254712345678 -> 254712345678
fn norm_phone(p: &str) -> Option<String> {
    let d: String = p.chars().filter(|c| c.is_ascii_digit()).collect();
    if d.len() == 10 && (d.starts_with("07") || d.starts_with("01")) {
        Some(format!("254{}", &d[1..]))
    } else if d.len() == 9 && (d.starts_with('7') || d.starts_with('1')) {
        Some(format!("254{d}"))
    } else if d.len() == 12 && d.starts_with("254") {
        Some(d)
    } else {
        None
    }
}

#[derive(Deserialize)]
struct StkReq { booking_id: Option<i64>, order_id: Option<i64>, phone: String, amount_cents: i64 }

/// Sends an M-Pesa PIN prompt to the customer's phone. The payment is only
/// recorded when Safaricom confirms it through the callback.
async fn mpesa_token(http: &reqwest::Client, cfg: &MpesaCfg) -> Result<String, AppError> {
    let tok: Value = http
        .get(format!("{}/oauth/v1/generate?grant_type=client_credentials", cfg.base))
        .basic_auth(&cfg.key, Some(&cfg.secret))
        .send().await.map_err(upstream)?
        .json().await.map_err(upstream)?;
    tok["access_token"].as_str().map(str::to_string).ok_or_else(|| upstream("no access token returned"))
}

/// Ask Safaricom whether this prompt was really paid.
async fn mpesa_confirmed(cfg: &MpesaCfg, checkout: &str, ts: &str) -> Result<bool, AppError> {
    let http = reqwest::Client::new();
    let access = mpesa_token(&http, cfg).await?;
    let v: Value = http
        .post(format!("{}/mpesa/stkpushquery/v1/query", cfg.base))
        .bearer_auth(access)
        .json(&json!({ "BusinessShortCode": cfg.shortcode, "Timestamp": ts, "CheckoutRequestID": checkout,
            "Password": B64.encode(format!("{}{}{}", cfg.shortcode, cfg.passkey, ts)) }))
        .send().await.map_err(upstream)?
        .json().await.map_err(upstream)?;
    Ok(v["ResultCode"] == "0" || v["ResultCode"] == 0)
}

async fn mpesa_stk(State(db): State<Db>, Json(b): Json<StkReq>) -> Res {
    let cfg = mpesa_cfg()?;
    if b.booking_id.is_some() == b.order_id.is_some() {
        return Err(bad("provide exactly one of booking_id or order_id"));
    }
    if b.amount_cents <= 0 || b.amount_cents % 100 != 0 {
        return Err(bad("amount_cents must be a positive whole number of shillings (a multiple of 100)"));
    }
    let phone = norm_phone(&b.phone).ok_or_else(|| bad("phone must be a Kenyan mobile number"))?;
    let ts: String = {
        let c = db.lock().unwrap();
        let (sql, id) = match b.booking_id {
            Some(id) => ("SELECT COUNT(*) FROM bookings WHERE id=?1", id),
            None => ("SELECT COUNT(*) FROM orders WHERE id=?1", b.order_id.unwrap_or(0)),
        };
        let n: i64 = c.query_row(sql, [id], |r| r.get(0))?;
        if n == 0 { return Err(rusqlite::Error::QueryReturnedNoRows.into()); }
        c.query_row("SELECT strftime('%Y%m%d%H%M%S','now')", [], |r| r.get(0))?
    };

    let http = reqwest::Client::new();
    let access = mpesa_token(&http, &cfg).await?;

    let body = json!({
        "BusinessShortCode": cfg.shortcode,
        "Password": B64.encode(format!("{}{}{}", cfg.shortcode, cfg.passkey, ts)),
        "Timestamp": ts,
        "TransactionType": "CustomerPayBillOnline",
        "Amount": b.amount_cents / 100,
        "PartyA": phone,
        "PartyB": cfg.shortcode,
        "PhoneNumber": phone,
        "CallBackURL": format!("{}/mpesa/callback/{}", cfg.callback_url.trim_end_matches('/'), cfg.callback_secret),
        "AccountReference": match b.booking_id { Some(id) => format!("BK{id}"), None => format!("OR{}", b.order_id.unwrap_or(0)) },
        "TransactionDesc": "Hotel payment"
    });
    let resp: Value = http
        .post(format!("{}/mpesa/stkpush/v1/processrequest", cfg.base))
        .bearer_auth(access)
        .json(&body)
        .send().await.map_err(upstream)?
        .json().await.map_err(upstream)?;
    if resp["ResponseCode"].as_str() != Some("0") {
        let why = resp["errorMessage"].as_str().or(resp["ResponseDescription"].as_str()).unwrap_or("unknown error");
        return Err(AppError(StatusCode::BAD_GATEWAY, format!("M-Pesa rejected the request: {why}")));
    }
    let checkout = resp["CheckoutRequestID"].as_str().ok_or_else(|| upstream("missing CheckoutRequestID"))?.to_string();

    let c = db.lock().unwrap();
    c.execute(
        "INSERT INTO mpesa_requests(checkout_request_id,booking_id,order_id,phone,amount_cents) VALUES(?1,?2,?3,?4,?5)",
        params![checkout, b.booking_id, b.order_id, phone, b.amount_cents],
    )?;
    Ok(Json(json!({ "checkout_request_id": checkout, "message": "Prompt sent. The customer must enter their M-Pesa PIN." })))
}

/// Public endpoint Safaricom calls with the result. It only accepts the secret
/// URL, only for requests we sent, and takes the amount from our own record.
async fn mpesa_callback(State(db): State<Db>, Path(secret): Path<String>, Json(v): Json<Value>) -> Res {
    let expected = std::env::var("MPESA_CALLBACK_SECRET").unwrap_or_default();
    if expected.is_empty() || secret != expected {
        return Err(AppError(StatusCode::NOT_FOUND, "not found".into()));
    }
    let ack = Json(json!({ "ResultCode": 0, "ResultDesc": "Accepted" }));
    let cb = &v["Body"]["stkCallback"];
    let checkout = cb["CheckoutRequestID"].as_str().unwrap_or("");
    let code = cb["ResultCode"].as_i64().unwrap_or(-1);
    let desc = cb["ResultDesc"].as_str().unwrap_or("").to_string();
    let receipt = cb["CallbackMetadata"]["Item"]
        .as_array()
        .and_then(|items| items.iter().find(|i| i["Name"] == "MpesaReceiptNumber"))
        .and_then(|i| i["Value"].as_str())
        .unwrap_or("")
        .to_string();

    if code == 0 && !receipt.is_empty() {
        let ts: Option<String> = {
            let c = db.lock().unwrap();
            c.query_row("SELECT strftime('%Y%m%d%H%M%S','now') FROM mpesa_requests WHERE checkout_request_id=?1 AND status='pending'",
                [checkout], |r| r.get(0)).ok()
        };
        let Some(ts) = ts else { return Ok(ack) };
        // Not confirmed: leave it pending and record nothing.
        if !mpesa_confirmed(&mpesa_cfg()?, checkout, &ts).await? {
            eprintln!("M-Pesa callback not confirmed for {checkout}");
            return Ok(ack);
        }
    }

    // The status change and the payment commit together. If either fails, the
    // request stays pending and the error is returned instead of an ack.
    let c = db.lock().unwrap();
    let tx = c.unchecked_transaction()?;
    let row: Option<(i64, Option<i64>, Option<i64>, i64)> = tx
        .query_row(
            "SELECT id, booking_id, order_id, amount_cents FROM mpesa_requests
             WHERE checkout_request_id=?1 AND status='pending'",
            [checkout],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok();
    if let Some((id, booking_id, order_id, amount_cents)) = row {
        let paid = code == 0 && !receipt.is_empty();
        tx.execute(
            "UPDATE mpesa_requests SET status=?1, receipt=?2, result_desc=?3 WHERE id=?4",
            params![if paid { "paid" } else { "failed" }, receipt, desc, id],
        )?;
        if paid {
            insert_payment(&tx, &NewPayment { booking_id, order_id, amount_cents, method: "mpesa".into(), reference: Some(receipt) })?;
        }
    }
    tx.commit()?;
    Ok(ack)
}

/// Ask Safaricom about a pending request. Records it only on confirmed success;
/// anything else leaves it pending, so a later callback can still arrive.
async fn mpesa_check(State(db): State<Db>, Path(id): Path<i64>) -> Res {
    let (checkout, ts): (String, String) = db.lock().unwrap().query_row(
        "SELECT checkout_request_id, strftime('%Y%m%d%H%M%S','now') FROM mpesa_requests WHERE id=?1",
        [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    if !mpesa_confirmed(&mpesa_cfg()?, &checkout, &ts).await? {
        return Ok(Json(json!({ "recorded": false, "message": "Safaricom has not confirmed this payment. Nothing was recorded." })));
    }
    let c = db.lock().unwrap();
    let tx = c.unchecked_transaction()?;
    if tx.execute("UPDATE mpesa_requests SET status='paid' WHERE id=?1 AND status<>'paid'", [id])? == 0 {
        return Ok(Json(json!({ "recorded": false, "message": "Already recorded." })));
    }
    let (booking_id, order_id, amount_cents) = tx.query_row(
        "SELECT booking_id, order_id, amount_cents FROM mpesa_requests WHERE id=?1", [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    // The status query returns no receipt number, so the request ID is the reference.
    insert_payment(&tx, &NewPayment { booking_id, order_id, amount_cents, method: "mpesa".into(), reference: Some(checkout) })?;
    tx.commit()?;
    Ok(Json(json!({ "recorded": true, "message": "Payment confirmed and recorded." })))
}

async fn list_mpesa(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    let sql = "SELECT id, checkout_request_id, booking_id, order_id, phone, amount_cents,
                      status, receipt, result_desc, created_at FROM mpesa_requests ORDER BY id DESC";
    Ok(Json(json!(rows(&c, sql, &[])?)))
}

// ---------- availability, audit, backups ----------
#[derive(Deserialize)]
struct Range { from: String, to: String }

/// Rooms with no reserved or checked-in booking overlapping from..to.
async fn availability(State(db): State<Db>, Query(q): Query<Range>) -> Res {
    let c = db.lock().unwrap();
    let valid: bool = c.query_row("SELECT COALESCE(date(?1)=?1 AND date(?2)=?2 AND ?1<?2, 0)",
        params![q.from, q.to], |r| r.get(0))?;
    if !valid { return Err(bad("'to' must be after 'from' (YYYY-MM-DD)")); }
    let sql = "SELECT id, number, kind, rate_cents FROM rooms
               WHERE id NOT IN (SELECT room_id FROM bookings
                                WHERE status IN ('reserved','checked_in')
                                  AND check_in < ?2 AND check_out > ?1)
               ORDER BY number";
    Ok(Json(json!(rows(&c, sql, &[&q.from, &q.to])?)))
}

async fn list_audit(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    Ok(Json(json!(rows(&c, "SELECT * FROM audit_log ORDER BY id DESC LIMIT 200", &[])?)))
}

/// Consistent snapshot of the whole database into ./backups/.
fn backup_now(c: &Connection) -> rusqlite::Result<String> {
    let _ = std::fs::create_dir_all("backups");
    let name: String = c.query_row(
        "SELECT 'backups/erp-' || strftime('%Y%m%d-%H%M%S','now') || '.db'",
        [],
        |r| r.get(0),
    )?;
    c.execute("VACUUM INTO ?1", [&name])?;
    Ok(name)
}

fn prune_backups(keep: usize) {
    if let Ok(rd) = std::fs::read_dir("backups") {
        let mut files: Vec<_> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
        files.sort();
        while files.len() > keep {
            let _ = std::fs::remove_file(files.remove(0));
        }
    }
}

async fn backup(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    let file = backup_now(&c)?;
    drop(c);
    prune_backups(14);
    Ok(Json(json!({ "file": file })))
}

// ---------- card payments (hosted checkout + signed webhook) ----------
// Card numbers never reach this server: the guest pays on the provider's page.
// Everything below is provider-independent except `card_create` and `card_confirmed`;
// a real gateway is added as one new match arm in each.
struct CardCfg {
    provider: String,         // "paystack" (real) or "mock" (tests)
    base: String,
    key: String,              // Paystack secret key (sk_test_... / sk_live_...)
    webhook_secret: String,   // HMAC key for webhooks (Paystack: the secret key itself)
    callback_secret: String,  // secret path segment of the webhook URL
    callback_url: String,     // public https address of this server
    fallback_email: String,   // Paystack requires an email; used when the guest has none
}

fn card_cfg() -> Result<CardCfg, AppError> {
    let get = |k: &str| {
        std::env::var(k).map_err(|_| {
            AppError(StatusCode::SERVICE_UNAVAILABLE, format!("Card payments not configured: set {k}"))
        })
    };
    let provider = get("CARD_PROVIDER")?;
    let key = get("CARD_API_KEY")?;
    let base = match std::env::var("CARD_API_BASE") {
        Ok(b) => b,
        Err(_) if provider == "paystack" => "https://api.paystack.co".to_string(),
        Err(_) => get("CARD_API_BASE")?, // not set: report which setting is missing
    };
    let webhook_secret = if provider == "paystack" { key.clone() } else { get("CARD_WEBHOOK_SECRET")? };
    Ok(CardCfg {
        provider,
        base,
        key,
        webhook_secret,
        callback_secret: get("CARD_CALLBACK_SECRET")?,
        callback_url: get("CARD_CALLBACK_URL")?,
        fallback_email: std::env::var("CARD_FALLBACK_EMAIL").unwrap_or_default(),
    })
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 { return None; }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

/// Same check with HMAC-SHA512 (what Paystack uses).
fn sig_ok_512(secret: &str, body: &[u8], sig_hex: &str) -> bool {
    let Some(sig) = hex_decode(sig_hex) else { return false };
    let Ok(mut mac) = HmacSha512::new_from_slice(secret.as_bytes()) else { return false };
    mac.update(body);
    mac.verify_slice(&sig).is_ok()
}

/// HMAC-SHA256 of the raw webhook body, hex-encoded, compared in constant time.
fn sig_ok(secret: &str, body: &[u8], sig_hex: &str) -> bool {
    let Some(sig) = hex_decode(sig_hex) else { return false };
    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else { return false };
    mac.update(body);
    mac.verify_slice(&sig).is_ok()
}

/// Adapter 1/4: ask the provider for a hosted checkout. Returns (provider_ref, url).
/// `amount_cents` is KES cents, which is also Paystack's "subunit" for KES.
async fn card_create(cfg: &CardCfg, label: &str, amount_cents: i64, email: &str) -> Result<(String, String), AppError> {
    let http = reqwest::Client::new();
    match cfg.provider.as_str() {
        "paystack" => {
            let reference = format!("{label}-{}", &new_key()[..12]); // unique per attempt
            let mut body = json!({ "email": email, "amount": amount_cents, "currency": "KES", "reference": reference });
            if let Ok(u) = std::env::var("CARD_RETURN_URL") { body["callback_url"] = json!(u); }
            let v: Value = http
                .post(format!("{}/transaction/initialize", cfg.base))
                .bearer_auth(&cfg.key)
                .json(&body)
                .send().await.map_err(upstream)?
                .json().await.map_err(upstream)?;
            if v["status"] != true {
                let why = v["message"].as_str().unwrap_or("unknown error");
                return Err(AppError(StatusCode::BAD_GATEWAY, format!("Paystack rejected the request: {why}")));
            }
            let url = v["data"]["authorization_url"].as_str().ok_or_else(|| upstream("no authorization_url returned"))?;
            let provider_ref = v["data"]["reference"].as_str().unwrap_or(&reference).to_string();
            Ok((provider_ref, url.to_string()))
        }
        "mock" => {
            let v: Value = http
                .post(format!("{}/checkout", cfg.base))
                .bearer_auth(&cfg.key)
                .json(&json!({
                    "reference": label, "amount_cents": amount_cents, "currency": "KES",
                    "callback_url": format!("{}/card/callback/{}", cfg.callback_url.trim_end_matches('/'), cfg.callback_secret)
                }))
                .send().await.map_err(upstream)?
                .json().await.map_err(upstream)?;
            let id = v["id"].as_str().ok_or_else(|| upstream("no id returned"))?.to_string();
            let url = v["checkout_url"].as_str().ok_or_else(|| upstream("no checkout_url returned"))?.to_string();
            Ok((id, url))
        }
        other => Err(AppError(
            StatusCode::NOT_IMPLEMENTED,
            format!("card provider '{other}' has no adapter yet (see CARD_PAYMENTS_BRIEF.md)"),
        )),
    }
}

/// Adapter 2/4: ask the provider whether this payment really succeeded, for the amount we expect.
async fn card_confirmed(cfg: &CardCfg, provider_ref: &str, amount_cents: i64) -> Result<bool, AppError> {
    let http = reqwest::Client::new();
    match cfg.provider.as_str() {
        "paystack" => {
            let v: Value = http
                .get(format!("{}/transaction/verify/{}", cfg.base, provider_ref))
                .bearer_auth(&cfg.key)
                .send().await.map_err(upstream)?
                .json().await.map_err(upstream)?;
            let d = &v["data"];
            Ok(v["status"] == true && d["status"] == "success" && d["amount"].as_i64() == Some(amount_cents) && d["currency"] == "KES")
        }
        "mock" => {
            let v: Value = http
                .get(format!("{}/status/{}", cfg.base, provider_ref))
                .bearer_auth(&cfg.key)
                .send().await.map_err(upstream)?
                .json().await.map_err(upstream)?;
            Ok(v["status"] == "paid")
        }
        _ => Ok(false),
    }
}

/// Adapter 3/4: is this webhook genuinely from the provider?
fn card_sig_ok(cfg: &CardCfg, headers: &HeaderMap, body: &[u8]) -> bool {
    let hdr = |h: &str| headers.get(h).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    match cfg.provider.as_str() {
        "paystack" => sig_ok_512(&cfg.webhook_secret, body, &hdr("x-paystack-signature")),
        _ => sig_ok(&cfg.webhook_secret, body, &hdr("x-signature")),
    }
}

/// Adapter 4/4: pull (reference, status, transaction id) out of a webhook, or None to ignore it.
fn card_event(cfg: &CardCfg, v: &Value) -> Option<(String, String, String)> {
    match cfg.provider.as_str() {
        "paystack" => {
            if v["event"] != "charge.success" { return None; }
            let d = &v["data"];
            Some((
                d["reference"].as_str()?.to_string(),
                "paid".to_string(),
                d["id"].as_i64().map(|i| i.to_string()).unwrap_or_default(),
            ))
        }
        _ => Some((
            v["reference"].as_str().unwrap_or("").to_string(),
            v["status"].as_str().unwrap_or("").to_string(),
            v["transaction_id"].as_str().unwrap_or("").to_string(),
        )),
    }
}

#[derive(Deserialize)]
struct CardReq { booking_id: Option<i64>, order_id: Option<i64>, amount_cents: i64 }

/// Creates a hosted checkout link for a booking or walk-in order.
async fn card_checkout(State(db): State<Db>, Json(b): Json<CardReq>) -> Res {
    let cfg = card_cfg()?;
    if b.booking_id.is_some() == b.order_id.is_some() {
        return Err(bad("provide exactly one of booking_id or order_id"));
    }
    if b.amount_cents <= 0 { return Err(bad("amount_cents must be positive")); }
    let email: String = {
        let c = db.lock().unwrap();
        let (sql, id) = match b.booking_id {
            Some(id) => ("SELECT COUNT(*) FROM bookings WHERE id=?1", id),
            None => ("SELECT COUNT(*) FROM orders WHERE id=?1", b.order_id.unwrap_or(0)),
        };
        let n: i64 = c.query_row(sql, [id], |r| r.get(0))?;
        if n == 0 { return Err(rusqlite::Error::QueryReturnedNoRows.into()); }
        match b.booking_id {
            Some(id) => c
                .query_row(
                    "SELECT COALESCE(g.email,'') FROM bookings b JOIN guests g ON g.id=b.guest_id WHERE b.id=?1",
                    [id],
                    |r| r.get(0),
                )
                .unwrap_or_default(),
            None => String::new(),
        }
    };
    let email = if email.is_empty() { cfg.fallback_email.clone() } else { email };
    if cfg.provider == "paystack" && email.is_empty() {
        return Err(AppError(
            StatusCode::SERVICE_UNAVAILABLE,
            "Paystack needs a customer email: add one to the guest, or set CARD_FALLBACK_EMAIL".into(),
        ));
    }
    let label = match b.booking_id { Some(id) => format!("BK{id}"), None => format!("OR{}", b.order_id.unwrap_or(0)) };
    let (provider_ref, url) = card_create(&cfg, &label, b.amount_cents, &email).await?;
    let c = db.lock().unwrap();
    c.execute(
        "INSERT INTO card_requests(provider_ref,booking_id,order_id,amount_cents,checkout_url) VALUES(?1,?2,?3,?4,?5)",
        params![provider_ref, b.booking_id, b.order_id, b.amount_cents, url],
    )?;
    Ok(Json(json!({ "provider_ref": provider_ref, "checkout_url": url })))
}

/// Public webhook. Needs the secret URL and a valid signature, only affects requests we
/// created, re-checks the result with the provider, uses our stored amount, and cannot pay twice.
async fn card_callback(State(db): State<Db>, Path(secret): Path<String>, headers: HeaderMap, body: Bytes) -> Res {
    let not_found = || AppError(StatusCode::NOT_FOUND, "not found".into());
    let cfg = card_cfg().map_err(|_| not_found())?;
    if secret != cfg.callback_secret { return Err(not_found()); }
    if !card_sig_ok(&cfg, &headers, &body) {
        return Err(AppError(StatusCode::UNAUTHORIZED, "bad signature".into()));
    }
    let v: Value = serde_json::from_slice(&body).map_err(|_| bad("invalid JSON"))?;
    let ack = || Json(json!({ "ok": true }));
    let Some((reference, status, txn)) = card_event(&cfg, &v) else { return Ok(ack()) };

    let row: Option<(i64, Option<i64>, Option<i64>, i64)> = {
        let c = db.lock().unwrap();
        c.query_row(
            "SELECT id, booking_id, order_id, amount_cents FROM card_requests
             WHERE provider_ref=?1 AND status='pending'",
            [&reference],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok()
    };
    let Some((id, booking_id, order_id, amount_cents)) = row else { return Ok(ack()) };
    if status == "failed" {
        let c = db.lock().unwrap();
        c.execute("UPDATE card_requests SET status='failed' WHERE id=?1 AND status='pending'", [id])?;
        return Ok(ack());
    }
    if status != "paid" || !card_confirmed(&cfg, &reference, amount_cents).await? { return Ok(ack()); }
    let c = db.lock().unwrap();
    let tx = c.unchecked_transaction()?;
    let claimed = tx.execute(
        "UPDATE card_requests SET status='paid', transaction_id=?1 WHERE id=?2 AND status='pending'",
        params![txn, id],
    )?;
    if claimed == 1 {
        let reference_used = if txn.is_empty() { reference } else { txn };
        insert_payment(&tx, &NewPayment { booking_id, order_id, amount_cents, method: "card".into(), reference: Some(reference_used) })?;
    }
    tx.commit()?;
    Ok(ack())
}

/// Same check for a card checkout.
async fn card_check(State(db): State<Db>, Path(id): Path<i64>) -> Res {
    let (reference, amount): (String, i64) = db.lock().unwrap().query_row(
        "SELECT provider_ref, amount_cents FROM card_requests WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    if !card_confirmed(&card_cfg()?, &reference, amount).await? {
        return Ok(Json(json!({ "recorded": false, "message": "The card provider has not confirmed this payment. Nothing was recorded." })));
    }
    let c = db.lock().unwrap();
    let tx = c.unchecked_transaction()?;
    if tx.execute("UPDATE card_requests SET status='paid' WHERE id=?1 AND status<>'paid'", [id])? == 0 {
        return Ok(Json(json!({ "recorded": false, "message": "Already recorded." })));
    }
    let (booking_id, order_id) = tx.query_row(
        "SELECT booking_id, order_id FROM card_requests WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    insert_payment(&tx, &NewPayment { booking_id, order_id, amount_cents: amount, method: "card".into(), reference: Some(reference) })?;
    tx.commit()?;
    Ok(Json(json!({ "recorded": true, "message": "Payment confirmed and recorded." })))
}

async fn list_card(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    let sql = "SELECT id, provider_ref, booking_id, order_id, amount_cents, status, transaction_id,
                      checkout_url, created_at FROM card_requests ORDER BY id DESC";
    Ok(Json(json!(rows(&c, sql, &[])?)))
}

// ---------- kitchen display and item removal ----------
/// Orders from the last 12 hours that the kitchen has not finished serving.
async fn kitchen_list(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    let tickets = rows(
        &c,
        "SELECT o.id AS order_id, COALESCE(o.table_no, 'Room ' || r.number) AS where_to,
                COALESCE(k.status,'new') AS status, o.created_at
         FROM orders o LEFT JOIN kitchen_tickets k ON k.order_id=o.id
         LEFT JOIN bookings b ON b.id=o.booking_id LEFT JOIN rooms r ON r.id=b.room_id
         WHERE o.created_at > datetime('now','-12 hours') AND COALESCE(k.status,'new') != 'served'
           AND EXISTS (SELECT 1 FROM order_items oi WHERE oi.order_id=o.id)
         ORDER BY o.id",
        &[],
    )?;
    let mut out = Vec::new();
    for mut t in tickets {
        let oid = t["order_id"].as_i64().unwrap_or(0);
        let items = rows(
            &c,
            "SELECT m.name, oi.qty FROM order_items oi JOIN menu_items m ON m.id=oi.menu_item_id WHERE oi.order_id=?1",
            &[&oid],
        )?;
        t["items"] = json!(items);
        out.push(t);
    }
    Ok(Json(json!(out)))
}

async fn kitchen_set(State(db): State<Db>, Path((order_id, status)): Path<(i64, String)>) -> Res {
    if !["preparing", "ready", "served"].contains(&status.as_str()) {
        return Err(bad("status must be preparing, ready or served"));
    }
    let c = db.lock().unwrap();
    c.execute(
        "INSERT INTO kitchen_tickets(order_id,status,started) VALUES(?1,?2,1)
         ON CONFLICT(order_id) DO UPDATE SET status=?2, started=1, updated_at=CURRENT_TIMESTAMP",
        params![order_id, status],
    )?;
    Ok(Json(json!({ "ok": true })))
}

/// Removes a whole line from an open order and returns its stock, but only while the
/// kitchen has not started the order (after that the food is made and the stock is gone).
async fn void_item(State(db): State<Db>, Path((id, item_id)): Path<(i64, i64)>) -> Res {
    let c = db.lock().unwrap();
    if status_of(&c, "orders", id)? != "open" { return Err(bad("order is not open")); }
    let (menu_id, qty): (i64, i64) = c.query_row(
        "SELECT menu_item_id, qty FROM order_items WHERE id=?1 AND order_id=?2",
        params![item_id, id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let started: i64 = c
        .query_row("SELECT started FROM kitchen_tickets WHERE order_id=?1", [id], |r| r.get(0))
        .unwrap_or(0);
    if started != 0 {
        return Err(AppError(StatusCode::CONFLICT, "the kitchen has already started this order; ask a manager".into()));
    }
    c.execute(
        "UPDATE stock_items SET qty = qty + ?2 *
           (SELECT qty_per_unit FROM recipes WHERE menu_item_id=?1 AND stock_item_id=stock_items.id)
         WHERE id IN (SELECT stock_item_id FROM recipes WHERE menu_item_id=?1)",
        params![menu_id, qty as f64],
    )?;
    c.execute("DELETE FROM order_items WHERE id=?1", [item_id])?;
    Ok(Json(json!({ "ok": true })))
}

// ---------- who am I (any signed-in role) ----------
async fn me(State(db): State<Db>, headers: HeaderMap) -> Res {
    let key = headers.get("x-api-key").and_then(|v| v.to_str().ok()).unwrap_or("");
    let c = db.lock().unwrap();
    let (name, role): (String, String) = c.query_row(
        "SELECT name, role FROM users WHERE api_key=?1
         UNION SELECT u.name, u.role FROM sessions s JOIN users u ON u.id=s.user_id
           WHERE s.token=?1 AND s.expires_at > datetime('now')",
        [key],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(Json(json!({ "name": name, "role": role })))
}

// ---------- health and demo data ----------
/// Public liveness check for uptime monitors and container health checks.
async fn health(State(db): State<Db>) -> Res {
    let c = db.lock().unwrap();
    let one: i64 = c.query_row("SELECT 1", [], |r| r.get(0))?;
    Ok(Json(json!({ "status": "ok", "database": one == 1 })))
}

/// `hotel-erp seed` loads demo rooms, menu, stock, staff and a booking. Safe to repeat.
fn seed(c: &Connection) -> rusqlite::Result<()> {
    c.execute_batch(r#"
INSERT OR IGNORE INTO rooms(number,kind,rate_cents) VALUES
  ('101','single',250000),('102','single',250000),('201','double',400000),
  ('202','double',400000),('301','suite',850000);
INSERT OR IGNORE INTO guests(id,name,phone,email) VALUES
  (1,'Amina Otieno','0712345678','amina@example.com'),(2,'John Kamau','0722000111',NULL);
INSERT OR IGNORE INTO menu_items(id,name,category,price_cents) VALUES
  (1,'Pilau','main',55000),(2,'Ugali & Sukuma','main',35000),(3,'Tilapia Fry','main',90000),
  (4,'Chai','drink',15000),(5,'Soda','drink',12000),(6,'Samosa','starter',10000);
INSERT OR IGNORE INTO stock_items(id,name,unit,qty,reorder_level) VALUES
  (1,'Rice','kg',40,10),(2,'Tilapia','pcs',25,8),(3,'Maize flour','kg',30,8),
  (4,'Tea leaves','kg',5,1),(5,'Soda bottles','pcs',96,24);
INSERT OR IGNORE INTO recipes(menu_item_id,stock_item_id,qty_per_unit) VALUES
  (1,1,0.15),(2,3,0.2),(3,2,1),(4,4,0.01),(5,5,1);
INSERT OR IGNORE INTO staff(id,name,role,phone) VALUES
  (1,'Joy Wanjiru','chef','0733111222'),(2,'Peter Odhiambo','front desk','0733333444'),
  (3,'Grace Achieng','housekeeper','0733555666');
INSERT INTO bookings(guest_id,room_id,check_in,check_out)
  SELECT 1,(SELECT id FROM rooms WHERE number='201'),date('now'),date('now','+2 days')
  WHERE NOT EXISTS (SELECT 1 FROM bookings);
"#)
}

// ---------- today (front-desk daily view) ----------
#[derive(Deserialize)]
struct TodayQ { date: Option<String> }

/// Arrivals, departures and exceptions for a date (defaults to the server's UTC date;
/// the web page sends the browser's local date).
async fn today(State(db): State<Db>, Query(qy): Query<TodayQ>) -> Res {
    let c = db.lock().unwrap();
    let date: String = match qy.date {
        Some(d) => d,
        None => c.query_row("SELECT date('now', ?1)", [tz_mod()], |r| r.get(0))?,
    };
    let valid: Option<String> = c.query_row("SELECT date(?1)", [&date], |r| r.get(0))?;
    if valid.as_deref() != Some(date.as_str()) { return Err(bad("date must be YYYY-MM-DD")); }
    let base = "SELECT b.id, g.name AS guest, g.phone, r.number AS room, b.check_in, b.check_out
                FROM bookings b JOIN guests g ON g.id=b.guest_id JOIN rooms r ON r.id=b.room_id WHERE ";
    let fetch = |cond: &str| rows(&c, &format!("{base}{cond} ORDER BY r.number"), &[&date]);
    let arrivals = fetch("b.status='reserved' AND b.check_in=?1")?;
    let late_arrivals = fetch("b.status='reserved' AND b.check_in<?1")?;
    let departures = fetch("b.status='checked_in' AND b.check_out=?1")?;
    let overdue = fetch("b.status='checked_in' AND b.check_out<?1")?;
    let in_house = fetch("b.status='checked_in' AND b.check_in<=?1 AND b.check_out>?1")?;
    let cleaning: i64 = c.query_row(
        "SELECT COUNT(*) FROM housekeeping_tasks WHERE status='pending'", [], |r| r.get(0))?;
    Ok(Json(json!({
        "date": date, "arrivals": arrivals, "late_arrivals": late_arrivals,
        "departures": departures, "overdue_departures": overdue,
        "in_house": in_house, "housekeeping_pending": cleaning
    })))
}

// ---------- room chart ----------
/// Rooms plus every booking touching from..to, for the front-desk grid (max 62 days).
async fn chart(State(db): State<Db>, Query(q): Query<Range>) -> Res {
    if q.from >= q.to { return Err(bad("'to' must be after 'from' (YYYY-MM-DD)")); }
    let c = db.lock().unwrap();
    let span: f64 = c.query_row("SELECT julianday(?2) - julianday(?1)", params![q.from, q.to], |r| r.get(0))?;
    if span > 62.0 { return Err(bad("the chart is limited to 62 days")); }
    let rooms = rows(&c, "SELECT id, number, kind FROM rooms ORDER BY number", &[])?;
    let bookings = rows(
        &c,
        "SELECT b.id, b.room_id, g.name AS guest, b.check_in, b.check_out, b.status
         FROM bookings b JOIN guests g ON g.id=b.guest_id
         WHERE b.status IN ('reserved','checked_in','checked_out')
           AND b.check_in < ?2 AND b.check_out > ?1 ORDER BY b.check_in",
        &[&q.from, &q.to],
    )?;
    Ok(Json(json!({ "from": q.from, "to": q.to, "rooms": rooms, "bookings": bookings })))
}

// ---------- reports and CSV export ----------
/// Sales and occupancy for from (inclusive) to to (exclusive). Room revenue is
/// accrued per night stayed inside the range, so a stay spanning two months splits correctly.
async fn summary(State(db): State<Db>, Query(q): Query<Range>) -> Res {
    if q.from >= q.to { return Err(bad("'to' must be after 'from' (YYYY-MM-DD)")); }
    let c = db.lock().unwrap();
    let rooms: i64 = c.query_row("SELECT COUNT(*) FROM rooms", [], |r| r.get(0))?;
    let days: f64 = c.query_row("SELECT julianday(?2) - julianday(?1)", params![q.from, q.to], |r| r.get(0))?;
    let overlap = "MAX(0, julianday(MIN(b.check_out, ?2)) - julianday(MAX(b.check_in, ?1)))";
    let nights: f64 = c.query_row(
        &format!("SELECT COALESCE(SUM({overlap}),0) FROM bookings b WHERE b.status IN ('checked_in','checked_out')"),
        params![q.from, q.to],
        |r| r.get(0),
    )?;
    let room_revenue: f64 = c.query_row(
        &format!(
            "SELECT COALESCE(SUM({overlap} * b.rate_cents + (SELECT COALESCE(SUM(a.delta_cents),0) FROM night_adjustments a
             WHERE a.booking_id=b.id AND a.night>=MAX(b.check_in, ?1) AND a.night<MIN(b.check_out, ?2))),0) FROM bookings b
             JOIN rooms r ON r.id=b.room_id WHERE b.status IN ('checked_in','checked_out')"
        ),
        params![q.from, q.to],
        |r| r.get(0),
    )?;
    let tz = tz_mod();
    let food: i64 = c.query_row(
        "SELECT COALESCE(SUM(oi.qty*oi.unit_price_cents),0) FROM orders o
         JOIN order_items oi ON oi.order_id=o.id
         WHERE o.status IN ('paid','room_charged')
           AND date(o.created_at, ?3) >= ?1 AND date(o.created_at, ?3) < ?2",
        params![q.from, q.to, tz],
        |r| r.get(0),
    )?;
    let expenses: i64 = c.query_row("SELECT COALESCE(SUM(amount_cents),0) FROM expenses WHERE expense_date >= ?1 AND expense_date < ?2", params![q.from,q.to], |r| r.get(0))?;
    let by_method = rows(
        &c,
        "SELECT method, COUNT(*) AS entries, SUM(amount_cents) AS total_cents FROM ledger
         WHERE date(created_at, ?3) >= ?1 AND date(created_at, ?3) < ?2 GROUP BY method ORDER BY method",
        &[&q.from, &q.to, &tz],
    )?;
    let capacity = rooms as f64 * days;
    let occupancy = if capacity > 0.0 { (nights / capacity * 1000.0).round() / 10.0 } else { 0.0 };
    let room_cents = room_revenue.round() as i64;
    Ok(Json(json!({
        "from": q.from, "to": q.to, "rooms": rooms,
        "room_nights_sold": nights.round() as i64,
        "occupancy_pct": occupancy,
        "room_revenue_cents": room_cents,
        "restaurant_revenue_cents": food,
        "total_revenue_cents": room_cents + food,
        "expenses_cents": expenses,
        "net_after_expenses_cents": room_cents + food - expenses,
        "collected_by_method": by_method
    })))
}

fn csv_cell(v: ValueRef) -> String {
    match v {
        ValueRef::Null | ValueRef::Blob(_) => String::new(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(t) => {
            let mut s = String::from_utf8_lossy(t).into_owned();
            // Stop spreadsheet formula injection from guest-supplied text.
            if s.starts_with(['=', '+', '-', '@']) { s.insert(0, '\''); }
            if s.contains([',', '"', '\n', '\r']) { s = format!("\"{}\"", s.replace('"', "\"\"")); }
            s
        }
    }
}

/// Admin-only CSV download of an allow-listed table.
async fn export_csv(State(db): State<Db>, Path(name): Path<String>) -> Result<Response, AppError> {
    let sql = match name.as_str() {
        "bookings" => "SELECT b.id, g.name AS guest, r.number AS room, b.check_in, b.check_out, b.status
                       FROM bookings b JOIN guests g ON g.id=b.guest_id JOIN rooms r ON r.id=b.room_id ORDER BY b.id",
        "payments" => "SELECT * FROM payments ORDER BY id",
        "orders" => "SELECT o.id, o.booking_id, o.table_no, o.status, o.created_at,
                            COALESCE(SUM(oi.qty*oi.unit_price_cents),0) AS total_cents
                     FROM orders o LEFT JOIN order_items oi ON oi.order_id=o.id GROUP BY o.id ORDER BY o.id",
        "guests" => "SELECT * FROM guests ORDER BY id",
        "menu_items" => "SELECT * FROM menu_items ORDER BY id",
        "stock_items" => "SELECT * FROM stock_items ORDER BY id",
        "mpesa_requests" => "SELECT * FROM mpesa_requests ORDER BY id",
        "audit_log" => "SELECT * FROM audit_log ORDER BY id",
        "payslips" => "SELECT p.id, s.name, p.month, p.gross_cents, p.deductions_cents, p.net_cents
                       FROM payslips p JOIN staff s ON s.id=p.staff_id ORDER BY p.id",
        "expenses" => "SELECT id, expense_date, category, description, amount_cents, payment_method, created_at FROM expenses ORDER BY expense_date, id",
        _ => return Err(AppError(StatusCode::NOT_FOUND, "unknown export".into())),
    };
    let c = db.lock().unwrap();
    let mut st = c.prepare(sql)?;
    let n = st.column_count();
    let mut out = st.column_names().join(",") + "\r\n";
    let mut q = st.query([])?;
    while let Some(r) = q.next()? {
        let line: Vec<String> = (0..n).map(|i| csv_cell(r.get_ref(i).unwrap_or(ValueRef::Null))).collect();
        out.push_str(&line.join(","));
        out.push_str("\r\n");
    }
    let resp = (
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}.csv\"")),
        ],
        out,
    )
        .into_response();
    Ok(resp)
}

// ---------- web UI ----------
async fn ui() -> axum::response::Html<&'static str> {
    axum::response::Html(include_str!("ui.html"))
}

// ---------- main ----------
#[tokio::main]
async fn main() {
    let conn = Connection::open("erp.db").expect("open db");
    conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
    conn.execute_batch(SCHEMA).expect("schema");
    migrate(&conn).expect("migrate");
    if std::env::args().nth(1).as_deref() == Some("seed") {
        seed(&conn).expect("seed");
        println!("Demo data added to erp.db (safe to run again).");
        return;
    }
    let users: i64 = conn.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0)).unwrap();
    if users == 0 {
        let key = std::env::var("ADMIN_KEY").unwrap_or_else(|_| new_key());
        conn.execute("INSERT INTO users(name,role,api_key) VALUES('admin','admin',?1)", [&key]).unwrap();
        println!("Admin API key (send as x-api-key header): {key}");
    }
    if let Ok(pw) = std::env::var("ADMIN_PASSWORD") {
        conn.execute(
            "INSERT OR REPLACE INTO credentials(user_id,password_hash) SELECT id,?1 FROM users WHERE name='admin'",
            [hash_pw(&pw)],
        )
        .unwrap();
        println!("Admin can sign in as 'admin' with ADMIN_PASSWORD.");
    }
    let db: Db = Arc::new(Mutex::new(conn));

    // Backup on start, then every 24 hours; the newest 14 are kept.
    let bk = db.clone();
    tokio::spawn(async move {
        loop {
            if let Ok(c) = bk.lock() {
                let _ = backup_now(&c);
            }
            prune_backups(14);
            tokio::time::sleep(std::time::Duration::from_secs(24 * 3600)).await;
        }
    });

    let app = Router::new()
        .route("/rooms", post(create_room).get(list_rooms))
        .route("/rooms/:id/ready", post(room_ready))
        .route("/rooms/:id", post(update_room))
        .route("/bookings/:id/change", post(change_stay))
        .route("/suppliers", post(create_supplier).get(list_suppliers))
        .route("/purchases", post(create_purchase).get(list_purchases))
        .route("/purchases/:id/:action", post(close_purchase))
        .route("/guests", post(create_guest).get(list_guests))
        .route("/guests/:id", get(guest_profile).post(update_guest))
        .route("/bookings", post(create_booking).get(list_bookings))
        .route("/bookings/:id/checkin", post(check_in))
        .route("/bookings/:id/checkout", post(check_out))
        .route("/bookings/:id/cancel", post(cancel_booking))
        .route("/bookings/:id/invoice", get(invoice))
        .route("/menu", post(create_item).get(list_menu))
        .route("/orders", post(create_order))
        .route("/orders/:id", get(get_order))
        .route("/orders/:id/items", post(add_order_item))
        .route("/orders/:id/pay", post(pay_order))
        .route("/dashboard", get(dashboard))
        .route("/users", post(create_user).get(list_users))
        .route("/users/:id/password", post(set_password))
        .route("/users/:id/active", post(set_active))
        .route("/users/:id/key", post(new_api_key))
        .route("/login", post(login))
        .route("/inventory", post(create_stock).get(list_stock))
        .route("/inventory/:id/restock", post(restock))
        .route("/menu/:id/recipe", post(set_recipe))
        .route("/staff", post(create_staff).get(list_staff))
        .route("/expenses", post(create_expense).get(list_expenses))
        .route("/reports/revenue", get(revenue_report))
        .route("/housekeeping", get(list_tasks))
        .route("/housekeeping/:id/assign", post(assign_task))
        .route("/housekeeping/:id/done", post(finish_task))
        .route("/shifts", post(create_shift).get(list_shifts))
        .route("/mpesa/stk", post(mpesa_stk))
        .route("/mpesa/requests", get(list_mpesa))
        .route("/mpesa/requests/:id/check", post(mpesa_check))
        .route("/card/requests/:id/check", post(card_check))
        .route("/mpesa/callback/:secret", post(mpesa_callback))
        .route("/availability", get(availability))
        .route("/audit", get(list_audit))
        .route("/chart", get(chart))
        .route("/today", get(today))
        .route("/health", get(health))
        .route("/me", get(me))
        .route("/kitchen", get(kitchen_list))
        .route("/kitchen/:order_id/:status", post(kitchen_set))
        .route("/orders/:id/items/:item_id/void", post(void_item))
        .route("/card/checkout", post(card_checkout))
        .route("/card/requests", get(list_card))
        .route("/card/callback/:secret", post(card_callback))
        .route("/reports/summary", get(summary))
        .route("/export/:name", get(export_csv))
        .route("/admin/backup", post(backup))
        .route("/payments", post(record_payment).get(list_payments))
        .route("/payroll", get(list_payslips))
        .route("/payroll/salary", post(set_salary))
        .route("/payroll/run", post(run_payroll))
        .route("/", get(ui))
        .route("/refunds", post(create_refund).get(list_refunds))
        .route("/rates", post(create_rate).get(list_rates))
        .route("/rates/:id/delete", post(delete_rate))
        .route("/reports/cashup", get(cashup))
        .layer(middleware::from_fn_with_state(db.clone(), auth))
        .layer(middleware::map_response(security_headers))
        .with_state(db);

    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    println!("ERP listening on http://localhost:3000");
    axum::serve(listener, app).await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_db() -> Db {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        c.execute_batch(SCHEMA).unwrap();
        migrate(&c).unwrap();
        Arc::new(Mutex::new(c))
    }

    fn val(r: Res) -> Value {
        match r {
            Ok(Json(v)) => v,
            Err(e) => panic!("handler failed: {} {}", e.0, e.1),
        }
    }

    async fn setup_room_and_guest(db: &Db) -> (i64, i64) {
        let room = val(create_room(
            State(db.clone()),
            Json(NewRoom { number: "101".into(), kind: "double".into(), rate_cents: 10_000 }),
        ).await)["id"].as_i64().unwrap();
        let guest = val(create_guest(
            State(db.clone()),
            Json(NewGuest { name: "Amina".into(), phone: None, email: None }),
        ).await)["id"].as_i64().unwrap();
        (room, guest)
    }

    fn booking(guest: i64, room: i64) -> NewBooking {
        NewBooking { guest_id: guest, room_id: room, check_in: "2037-12-24".into(), check_out: "2037-12-27".into() }
    }

    #[tokio::test]
    async fn stay_invoice_payment_and_housekeeping_flow() {
        let db = test_db();
        let (room, guest) = setup_room_and_guest(&db).await;
        let b = val(create_booking(State(db.clone()), Json(booking(guest, room))).await)["id"].as_i64().unwrap();

        // the same room and dates cannot be booked twice
        assert!(create_booking(State(db.clone()), Json(booking(guest, room))).await.is_err());

        val(check_in(State(db.clone()), Path(b)).await);

        // room charge: 2 x 500 = 1000 on top of 3 nights x 10000
        let item = val(create_item(
            State(db.clone()),
            Json(NewItem { name: "Pilau".into(), category: "main".into(), price_cents: 500 }),
        ).await)["id"].as_i64().unwrap();
        let order = val(create_order(
            State(db.clone()),
            Json(NewOrder { booking_id: Some(b), table_no: None }),
        ).await)["id"].as_i64().unwrap();
        val(add_order_item(State(db.clone()), Path(order), Json(AddItem { menu_item_id: item, qty: 2 })).await);

        let inv = val(invoice(State(db.clone()), Path(b)).await);
        assert_eq!(inv["grand_total_cents"], 31_000);

        val(record_payment(State(db.clone()), Json(NewPayment {
            booking_id: Some(b), order_id: None, amount_cents: 31_000,
            method: "mpesa".into(), reference: Some("QWE123".into()),
        })).await);
        let inv = val(invoice(State(db.clone()), Path(b)).await);
        assert_eq!(inv["balance_due_cents"], 0);

        // checkout puts the room into cleaning and creates a task; finishing it frees the room
        val(check_out(State(db.clone()), Path(b)).await);
        let status: String = db.lock().unwrap()
            .query_row("SELECT status FROM rooms WHERE id=?1", [room], |r| r.get(0)).unwrap();
        assert_eq!(status, "cleaning");
        val(finish_task(State(db.clone()), Path(1)).await);
        let status: String = db.lock().unwrap()
            .query_row("SELECT status FROM rooms WHERE id=?1", [room], |r| r.get(0)).unwrap();
        assert_eq!(status, "available");
    }

    #[tokio::test]
    async fn bad_dates_and_occupied_rooms_are_rejected() {
        let db = test_db();
        let (guest, room) = setup_room_and_guest(&db).await;
        let book = |a: &str, b: &str| create_booking(State(db.clone()),
            Json(NewBooking { guest_id: guest, room_id: room, check_in: a.into(), check_out: b.into() }));
        assert!(book("2038-1-5", "2038-1-9").await.is_err());
        assert!(book("abc", "abd").await.is_err());
        assert!(book("2038-02-30", "2038-03-05").await.is_err());
        let first = val(book("2038-01-05", "2038-01-06").await)["id"].as_i64().unwrap();
        let second = val(book("2038-01-06", "2038-01-07").await)["id"].as_i64().unwrap();
        val(check_in(State(db.clone()), Path(first)).await);
        assert!(check_in(State(db.clone()), Path(second)).await.is_err());
    }

    #[tokio::test]
    async fn overstay_is_billed_on_preview_and_at_check_out() {
        let db = test_db();
        let (guest, room) = setup_room_and_guest(&db).await;
        let day = |m: &str| -> String { db.lock().unwrap().query_row("SELECT date('now', ?1, ?2)", params![tz_mod(), m], |r| r.get(0)).unwrap() };
        let (from, to) = (day("-3 days"), day("-2 days"));
        let id = val(create_booking(State(db.clone()), Json(NewBooking { guest_id: guest, room_id: room, check_in: from, check_out: to.clone() })).await)["id"].as_i64().unwrap();
        val(check_in(State(db.clone()), Path(id)).await);
        let v = val(invoice(State(db.clone()), Path(id)).await);
        assert_eq!((v["nights"].as_i64(), v["overstay_nights"].as_i64()), (Some(3), Some(2)));
        let stored: String = db.lock().unwrap().query_row("SELECT check_out FROM bookings WHERE id=?1", [id], |r| r.get(0)).unwrap();
        assert_eq!(stored, to); // the preview saved nothing
        assert_eq!(val(check_out(State(db.clone()), Path(id)).await)["overstay_nights"], 2);
        let after = val(invoice(State(db.clone()), Path(id)).await);
        assert_eq!(after["room_total_cents"], v["room_total_cents"]);
    }

    #[tokio::test]
    async fn stock_is_deducted_and_oversell_is_blocked() {
        let db = test_db();
        let item = val(create_item(
            State(db.clone()),
            Json(NewItem { name: "Burger".into(), category: "main".into(), price_cents: 800 }),
        ).await)["id"].as_i64().unwrap();
        let stock = val(create_stock(
            State(db.clone()),
            Json(NewStock { name: "Buns".into(), unit: "pcs".into(), qty: 3.0, reorder_level: 1.0 }),
        ).await)["id"].as_i64().unwrap();
        val(set_recipe(State(db.clone()), Path(item), Json(RecipeLine { stock_item_id: stock, qty_per_unit: 1.0 })).await);
        let order = val(create_order(
            State(db.clone()),
            Json(NewOrder { booking_id: None, table_no: Some("T1".into()) }),
        ).await)["id"].as_i64().unwrap();

        val(add_order_item(State(db.clone()), Path(order), Json(AddItem { menu_item_id: item, qty: 3 })).await);
        // stock is now 0, so one more must fail
        assert!(add_order_item(State(db.clone()), Path(order), Json(AddItem { menu_item_id: item, qty: 1 })).await.is_err());

        // paying the full walk-in amount closes the order
        val(record_payment(State(db.clone()), Json(NewPayment {
            booking_id: None, order_id: Some(order), amount_cents: 2_400,
            method: "cash".into(), reference: None,
        })).await);
        let status: String = db.lock().unwrap()
            .query_row("SELECT status FROM orders WHERE id=?1", [order], |r| r.get(0)).unwrap();
        assert_eq!(status, "paid");
    }

    #[tokio::test]
    async fn password_login_issues_session() {
        let db = test_db();
        let mk = |pw: &str| NewUser { name: "amina".into(), role: "front_desk".into(), password: Some(pw.into()) };
        assert!(create_user(State(db.clone()), Json(mk("short"))).await.is_err());
        val(create_user(State(db.clone()), Json(mk("correct-horse"))).await);
        let ok = val(login(State(db.clone()), HeaderMap::new(), Json(Login { name: "amina".into(), password: "correct-horse".into() })).await);
        assert_eq!(ok["role"], "front_desk");
        assert!(ok["token"].as_str().unwrap().len() >= 32);
        assert!(login(State(db.clone()), HeaderMap::new(), Json(Login { name: "amina".into(), password: "wrong-pass".into() })).await.is_err());
    }

    #[test]
    fn csv_cells_are_escaped_and_safe() {
        assert_eq!(csv_cell(ValueRef::Text(b"plain")), "plain");
        assert_eq!(csv_cell(ValueRef::Text(b"a,b")), "\"a,b\"");
        assert_eq!(csv_cell(ValueRef::Text(b"say \"hi\"")), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_cell(ValueRef::Text(b"=1+1")), "'=1+1");
        assert_eq!(csv_cell(ValueRef::Integer(-5)), "-5");
    }

    #[tokio::test]
    async fn summary_splits_stay_nights_by_range() {
        let db = test_db();
        let (room, guest) = setup_room_and_guest(&db).await;
        let b = val(create_booking(State(db.clone()), Json(NewBooking {
            guest_id: guest, room_id: room, check_in: "2037-12-30".into(), check_out: "2038-01-02".into(),
        })).await)["id"].as_i64().unwrap();
        val(check_in(State(db.clone()), Path(b)).await);
        // Dec 1 - Jan 1 contains the nights of Dec 30 and Dec 31 only (2 of 3 nights)
        let r = val(summary(State(db.clone()), Query(Range { from: "2037-12-01".into(), to: "2038-01-01".into() })).await);
        assert_eq!(r["room_nights_sold"], 2);
        assert_eq!(r["room_revenue_cents"], 20_000);
        assert_eq!(r["occupancy_pct"], 6.5); // 2 nights / (1 room x 31 days)
    }

    #[tokio::test]
    async fn today_lists_arrivals_departures_and_overdue() {
        let db = test_db();
        let (room, guest) = setup_room_and_guest(&db).await;
        let b = val(create_booking(State(db.clone()), Json(booking(guest, room))).await)["id"].as_i64().unwrap();
        let on = |d: &str| TodayQ { date: Some(d.into()) };
        let r = val(today(State(db.clone()), Query(on("2037-12-24"))).await);
        assert_eq!(r["arrivals"].as_array().unwrap().len(), 1);
        let r = val(today(State(db.clone()), Query(on("2037-12-25"))).await);
        assert_eq!(r["late_arrivals"].as_array().unwrap().len(), 1); // never checked in
        val(check_in(State(db.clone()), Path(b)).await);
        let r = val(today(State(db.clone()), Query(on("2037-12-25"))).await);
        assert_eq!(r["in_house"].as_array().unwrap().len(), 1);
        // the booking checks out on the 27th: departing that day, overdue the day after
        let r = val(today(State(db.clone()), Query(on("2037-12-27"))).await);
        assert_eq!(r["departures"].as_array().unwrap().len(), 1);
        assert_eq!(r["overdue_departures"].as_array().unwrap().len(), 0);
        let r = val(today(State(db.clone()), Query(on("2037-12-28"))).await);
        assert_eq!(r["departures"].as_array().unwrap().len(), 0);
        assert_eq!(r["overdue_departures"].as_array().unwrap().len(), 1);
        assert!(today(State(db.clone()), Query(on("not-a-date"))).await.is_err());
    }

    #[test]
    fn seed_is_repeatable_and_usable() {
        let db = test_db();
        for _ in 0..2 { seed(&db.lock().unwrap()).unwrap(); }
        let count = |t: &str| -> i64 {
            db.lock().unwrap().query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0)).unwrap()
        };
        assert_eq!((count("rooms"), count("menu_items"), count("bookings")), (5, 6, 1));
        assert_eq!(tz_mod(), "+0 hours");
    }

    #[test]
    fn webhook_signatures_are_verified() {
        let sign = |k: &str, b: &[u8]| -> String {
            let mut m = HmacSha256::new_from_slice(k.as_bytes()).unwrap();
            m.update(b);
            m.finalize().into_bytes().iter().map(|x| format!("{x:02x}")).collect()
        };
        let good = sign("k", b"{\"a\":1}");
        assert!(sig_ok("k", b"{\"a\":1}", &good));
        assert!(!sig_ok("k", b"{\"a\":2}", &good)); // body changed
        assert!(!sig_ok("other", b"{\"a\":1}", &good)); // wrong key
        assert!(!sig_ok("k", b"{\"a\":1}", "zz")); // not hex
    }

    #[tokio::test]
    async fn void_restores_stock_until_kitchen_starts() {
        let db = test_db();
        let item = val(create_item(State(db.clone()), Json(NewItem { name: "Burger".into(), category: "main".into(), price_cents: 800 })).await)["id"].as_i64().unwrap();
        let stock = val(create_stock(State(db.clone()), Json(NewStock { name: "Buns".into(), unit: "pcs".into(), qty: 10.0, reorder_level: 1.0 })).await)["id"].as_i64().unwrap();
        val(set_recipe(State(db.clone()), Path(item), Json(RecipeLine { stock_item_id: stock, qty_per_unit: 1.0 })).await);
        let order = val(create_order(State(db.clone()), Json(NewOrder { booking_id: None, table_no: Some("T1".into()) })).await)["id"].as_i64().unwrap();
        let buns = || -> f64 { db.lock().unwrap().query_row("SELECT qty FROM stock_items WHERE id=?1", [stock], |r| r.get(0)).unwrap() };

        let line = val(add_order_item(State(db.clone()), Path(order), Json(AddItem { menu_item_id: item, qty: 2 })).await)["id"].as_i64().unwrap();
        assert_eq!(buns(), 8.0);
        val(void_item(State(db.clone()), Path((order, line))).await); // mistake corrected
        assert_eq!(buns(), 10.0);
        assert_eq!(val(get_order(State(db.clone()), Path(order)).await)["items"].as_array().unwrap().len(), 0);

        let line2 = val(add_order_item(State(db.clone()), Path(order), Json(AddItem { menu_item_id: item, qty: 1 })).await)["id"].as_i64().unwrap();
        let k = val(kitchen_list(State(db.clone())).await);
        assert_eq!((k.as_array().unwrap().len(), k[0]["status"].as_str().unwrap()), (1, "new"));
        assert_eq!(k[0]["items"][0]["qty"], 1);

        val(kitchen_set(State(db.clone()), Path((order, "preparing".into()))).await);
        assert!(void_item(State(db.clone()), Path((order, line2))).await.is_err()); // food is being made
        assert_eq!(buns(), 9.0);
        assert!(kitchen_set(State(db.clone()), Path((order, "burnt".into()))).await.is_err());
        // a new dish added later does not make an already-started order voidable again
        let line3 = val(add_order_item(State(db.clone()), Path(order), Json(AddItem { menu_item_id: item, qty: 1 })).await)["id"].as_i64().unwrap();
        assert!(void_item(State(db.clone()), Path((order, line3))).await.is_err());
        val(kitchen_set(State(db.clone()), Path((order, "served".into()))).await);
        assert_eq!(val(kitchen_list(State(db.clone())).await).as_array().unwrap().len(), 0);
    }

    #[test]
    fn paystack_webhooks_use_sha512_and_charge_success() {
        let cfg = CardCfg {
            provider: "paystack".into(), base: String::new(), key: "sk_test_abc".into(),
            webhook_secret: "sk_test_abc".into(), callback_secret: "s".into(),
            callback_url: String::new(), fallback_email: String::new(),
        };
        let body = br#"{"event":"charge.success","data":{"id":302961,"reference":"BK1-abc","amount":400000,"status":"success"}}"#;
        let mut mac = HmacSha512::new_from_slice(b"sk_test_abc").unwrap();
        mac.update(body);
        let sig: String = mac.finalize().into_bytes().iter().map(|x| format!("{x:02x}")).collect();
        assert_eq!(sig.len(), 128);
        assert!(sig_ok_512("sk_test_abc", body, &sig));
        assert!(!sig_ok_512("sk_test_abc", b"tampered", &sig));
        assert!(!sig_ok("sk_test_abc", body, &sig)); // a SHA-256 check must not accept it
        let mut h = HeaderMap::new();
        h.insert("x-paystack-signature", sig.parse().unwrap());
        assert!(card_sig_ok(&cfg, &h, body));
        let ev: Value = serde_json::from_slice(body).unwrap();
        assert_eq!(card_event(&cfg, &ev), Some(("BK1-abc".into(), "paid".into(), "302961".into())));
        let other = json!({ "event": "transfer.success", "data": { "reference": "x" } });
        assert_eq!(card_event(&cfg, &other), None);
    }

    #[tokio::test]
    async fn payroll_is_not_duplicated() {
        let db = test_db();
        let staff = val(create_staff(
            State(db.clone()),
            Json(NewStaff { name: "Joy".into(), role: "chef".into(), phone: None }),
        ).await)["id"].as_i64().unwrap();
        val(set_salary(State(db.clone()), Json(Salary { staff_id: staff, monthly_cents: 50_000 })).await);
        let run = || RunPayroll { month: "2037-12".into(), deduction_pct: Some(10.0) };
        assert_eq!(val(run_payroll(State(db.clone()), Json(run())).await)["payslips_created"], 1);
        assert_eq!(val(run_payroll(State(db.clone()), Json(run())).await)["payslips_created"], 0);
        let slips = val(list_payslips(State(db.clone())).await);
        assert_eq!(slips[0]["net_cents"], 45_000);
    }

    #[tokio::test]
    async fn guest_profile_totals_match_invoice_and_edits_save() {
        let db = test_db();
        let (room, guest) = setup_room_and_guest(&db).await;
        let b = val(create_booking(State(db.clone()), Json(booking(guest, room))).await)["id"].as_i64().unwrap();

        // a reservation is listed but not yet counted as a stay
        let p = val(guest_profile(State(db.clone()), Path(guest)).await);
        assert_eq!(p["summary"]["stays"], 0);
        assert_eq!(p["summary"]["balance_due_cents"], 0);
        assert_eq!(p["stays"][0]["total_cents"], 30_000);

        val(check_in(State(db.clone()), Path(b)).await);
        val(record_payment(State(db.clone()), Json(NewPayment {
            booking_id: Some(b), order_id: None, amount_cents: 12_000,
            method: "cash".into(), reference: None,
        })).await);
        let p = val(guest_profile(State(db.clone()), Path(guest)).await);
        let inv = val(invoice(State(db.clone()), Path(b)).await);
        assert_eq!(p["summary"]["stays"], 1);
        assert_eq!(p["summary"]["nights"], 3);
        assert_eq!(p["summary"]["charged_cents"], inv["grand_total_cents"]);
        assert_eq!(p["summary"]["balance_due_cents"], inv["balance_due_cents"]);

        let edit = |name: &str| Json(GuestEdit {
            name: name.into(), phone: Some("0700000000".into()), email: None, notes: Some("Quiet room".into()),
        });
        val(update_guest(State(db.clone()), Path(guest), edit("Amina O")).await);
        let p = val(guest_profile(State(db.clone()), Path(guest)).await);
        assert_eq!(p["guest"]["name"], "Amina O");
        assert_eq!(p["guest"]["notes"], "Quiet room");
        assert!(update_guest(State(db.clone()), Path(guest), edit("  ")).await.is_err());
        assert!(update_guest(State(db.clone()), Path(999), edit("X")).await.is_err());
        assert!(guest_profile(State(db.clone()), Path(999)).await.is_err());
    }

    #[test]
    fn migrate_adds_guest_notes_once() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE guests(id INTEGER PRIMARY KEY, name TEXT NOT NULL, phone TEXT, email TEXT);
            CREATE TABLE rooms(id INTEGER PRIMARY KEY, rate_cents INTEGER); CREATE TABLE users(id INTEGER); CREATE TABLE login_failures(name TEXT); CREATE TABLE bookings(id INTEGER PRIMARY KEY, room_id INTEGER);
            INSERT INTO rooms VALUES(1,500); INSERT INTO bookings VALUES(1,1);").unwrap();
        migrate(&c).unwrap();
        migrate(&c).unwrap();
        c.execute("INSERT INTO guests(name,notes) VALUES('A','n')", []).unwrap();
    }

    #[tokio::test]
    async fn rate_is_locked_stays_move_and_purchases_receive_once() {
        let db = test_db();
        let (room, guest) = setup_room_and_guest(&db).await;
        let b = val(create_booking(State(db.clone()), Json(booking(guest, room))).await)["id"].as_i64().unwrap();
        val(update_room(State(db.clone()), Path(room), Json(NewRoom { number: "101".into(), kind: "double".into(), rate_cents: 20_000 })).await);
        assert_eq!(val(invoice(State(db.clone()), Path(b)).await)["grand_total_cents"], 30_000);

        let other = val(create_room(State(db.clone()), Json(NewRoom { number: "102".into(), kind: "double".into(), rate_cents: 90_000 })).await)["id"].as_i64().unwrap();
        val(check_in(State(db.clone()), Path(b)).await);
        val(change_stay(State(db.clone()), Path(b), Json(StayChange { room_id: Some(other), check_out: Some("2037-12-28".into()) })).await);
        assert_eq!(val(invoice(State(db.clone()), Path(b)).await)["grand_total_cents"], 40_000);
        assert_eq!(status_of(&db.lock().unwrap(), "rooms", room).unwrap(), "cleaning");
        assert!(change_stay(State(db.clone()), Path(b), Json(StayChange { room_id: None, check_out: Some("2037-12-24".into()) })).await.is_err());

        db.lock().unwrap().execute("INSERT INTO stock_items(name,unit) VALUES('Rice','kg')", []).unwrap();
        let sup = val(create_supplier(State(db.clone()), Json(NewSupplier { name: "Lake Traders".into(), phone: None })).await)["id"].as_i64().unwrap();
        let po = val(create_purchase(State(db.clone()), Json(NewPurchase { supplier_id: sup, stock_item_id: 1, qty: 5.0, cost_cents: 900 })).await)["id"].as_i64().unwrap();
        val(close_purchase(State(db.clone()), Path((po, "receive".into()))).await);
        assert!(close_purchase(State(db.clone()), Path((po, "receive".into()))).await.is_err());
        let c = db.lock().unwrap();
        let (qty, spent): (f64, i64) = c.query_row("SELECT (SELECT qty FROM stock_items), (SELECT SUM(amount_cents) FROM expenses)", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((qty, spent), (5.0, 900));
    }

    #[tokio::test]
    async fn seasonal_rates_refunds_and_cashup() {
        let db = test_db();
        let (room, guest) = setup_room_and_guest(&db).await;
        let rule = |p| Json(NewRate { name: "Weekend".into(), percent: p, start_date: "2037-01-01".into(), end_date: "2038-12-31".into(), weekends_only: Some(1) });
        val(create_rate(State(db.clone()), rule(50)).await);
        // 24-27 Dec 2026 is Thursday, Friday, Saturday nights: two are weekend nights
        let b = val(create_booking(State(db.clone()), Json(booking(guest, room))).await)["id"].as_i64().unwrap();
        val(create_rate(State(db.clone()), rule(100)).await); // later rules do not reprice it
        assert_eq!(val(invoice(State(db.clone()), Path(b)).await)["grand_total_cents"], 40_000);
        val(change_stay(State(db.clone()), Path(b), Json(StayChange { room_id: None, check_out: Some("2037-12-26".into()) })).await);
        assert_eq!(val(invoice(State(db.clone()), Path(b)).await)["grand_total_cents"], 25_000);

        val(record_payment(State(db.clone()), Json(NewPayment { booking_id: Some(b), order_id: None, amount_cents: 9_000, method: "cash".into(), reference: None })).await);
        let refund = |a| Json(NewRefund { booking_id: Some(b), order_id: None, amount_cents: a, method: "cash".into(), reason: "deposit".into(), reference: None });
        assert!(create_refund(State(db.clone()), refund(9_001)).await.is_err());
        val(create_refund(State(db.clone()), refund(4_000)).await);
        assert_eq!(val(invoice(State(db.clone()), Path(b)).await)["paid_cents"], 5_000);
        let today: String = db.lock().unwrap().query_row("SELECT date('now', ?1)", [tz_mod()], |r| r.get(0)).unwrap();
        assert_eq!(val(cashup(State(db.clone()), Query(Day { date: today })).await)["expected_cash_in_till_cents"], 5_000);
    }

    #[tokio::test]
    async fn disabled_users_are_blocked_and_last_admin_is_kept() {
        let db = test_db();
        let id = |n: &str, r: &str| (n.to_string(), r.to_string());
        let mut ids = vec![];
        for (name, role) in [id("boss", "admin"), id("sam", "waiter")] {
            ids.push(val(create_user(State(db.clone()), Json(NewUser { name, role, password: Some("long-password".into()) })).await)["id"].as_i64().unwrap());
        }
        let sign_in = || login(State(db.clone()), HeaderMap::new(), Json(Login { name: "sam".into(), password: "long-password".into() }));
        assert!(sign_in().await.is_ok());
        assert!(set_active(State(db.clone()), Path(ids[0]), Json(Active { active: 0 })).await.is_err());
        val(set_active(State(db.clone()), Path(ids[1]), Json(Active { active: 0 })).await);
        assert!(sign_in().await.is_err());
    }

    #[tokio::test]
    async fn forged_mpesa_success_is_not_recorded() {
        let mock = Router::new()
            .route("/oauth/v1/generate", get(|| async { Json(json!({ "access_token": "t" })) }))
            .route("/mpesa/stkpushquery/v1/query", post(|Json(q): Json<Value>| async move {
                Json(json!({ "ResultCode": if q["CheckoutRequestID"] == "real" { "0" } else { "1032" } }))
            }));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, mock).await.unwrap() });
        std::env::set_var("MPESA_BASE", base);
        for k in ["MPESA_KEY", "MPESA_SECRET", "MPESA_SHORTCODE", "MPESA_PASSKEY", "MPESA_CALLBACK_URL", "MPESA_CALLBACK_SECRET"] {
            std::env::set_var(k, "test");
        }
        let db = test_db();
        let (room, guest) = setup_room_and_guest(&db).await;
        let b = val(create_booking(State(db.clone()), Json(booking(guest, room))).await)["id"].as_i64().unwrap();
        for id in ["fake", "real"] {
            db.lock().unwrap().execute("INSERT INTO mpesa_requests(checkout_request_id,booking_id,phone,amount_cents) VALUES(?1,?2,'254700000000',100)", params![id, b]).unwrap();
            let cb = json!({ "Body": { "stkCallback": { "CheckoutRequestID": id, "ResultCode": 0,
                "CallbackMetadata": { "Item": [{ "Name": "MpesaReceiptNumber", "Value": "ABC" }] } } } });
            if id == "real" {
                // A failed ledger write must not mark the request paid; a retry then succeeds.
                db.lock().unwrap().execute_batch("CREATE TRIGGER boom BEFORE INSERT ON payments BEGIN SELECT RAISE(ABORT,'disk'); END;").unwrap();
                assert!(mpesa_callback(State(db.clone()), Path("test".into()), Json(cb.clone())).await.is_err());
                let c = db.lock().unwrap();
                let status: String = c.query_row("SELECT status FROM mpesa_requests WHERE checkout_request_id='real'", [], |r| r.get(0)).unwrap();
                assert_eq!(status, "pending");
                c.execute_batch("DROP TRIGGER boom").unwrap();
            }
            val(mpesa_callback(State(db.clone()), Path("test".into()), Json(cb)).await);
        }
        assert_eq!(val(invoice(State(db.clone()), Path(b)).await)["paid_cents"], 100);

        // No callback at all: the recheck records a confirmed payment exactly once.
        db.lock().unwrap().execute_batch("DELETE FROM payments; UPDATE mpesa_requests SET status='pending';").unwrap();
        let ids = |name: &str| -> i64 { db.lock().unwrap().query_row("SELECT id FROM mpesa_requests WHERE checkout_request_id=?1", [name], |r| r.get(0)).unwrap() };
        let (fake, real) = (ids("fake"), ids("real"));
        assert_eq!(val(mpesa_check(State(db.clone()), Path(fake)).await)["recorded"], false);
        assert_eq!(val(mpesa_check(State(db.clone()), Path(real)).await)["recorded"], true);
        assert_eq!(val(mpesa_check(State(db.clone()), Path(real)).await)["recorded"], false);
        assert_eq!(val(invoice(State(db.clone()), Path(b)).await)["paid_cents"], 100);
    }
}
