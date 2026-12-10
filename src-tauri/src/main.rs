#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod error;

use base64::{engine::general_purpose::STANDARD, Engine};
use error::{AppError, R};
use rusqlite::{
    params,
    types::{Value as SV, ValueRef},
    Connection, OptionalExtension, ToSql,
};
use serde_json::{json, Map, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
};
use tauri::{Manager, State};
use tauri_plugin_notification::NotificationExt;

/// Shared application state: the `SQLite` connection and the app data directory.
struct Db {
    conn: Mutex<Connection>,
    dir: PathBuf,
}

impl Db {
    /// Locks the connection. A poisoned lock is recovered instead of bricking
    /// every later command: `SQLite` keeps its own consistency across a panic.
    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

const TABLES: [&str; 15] = ["workspaces","boards","lists","cards","labels","card_labels","checklist_items","attachments","card_deps","activity","inbox","templates","settings","milestones","filters"];
const CARDS_SQL: &str = "SELECT c.*,
 (SELECT COUNT(*) FROM checklist_items WHERE card_id=c.id) AS ck_total,
 (SELECT COUNT(*) FROM checklist_items WHERE card_id=c.id AND done=1) AS ck_done,
 (SELECT group_concat(lb.color||'|'||lb.name||'|'||lb.id,';') FROM card_labels cl JOIN labels lb ON lb.id=cl.label_id WHERE cl.card_id=c.id) AS labels,
 (SELECT COUNT(*) FROM card_deps d JOIN cards x ON x.id=d.depends_on WHERE d.card_id=c.id AND x.done=0) AS blocked,
 (SELECT COUNT(*) FROM attachments WHERE card_id=c.id) AS att
 FROM cards c JOIN lists l ON l.id=c.list_id WHERE l.board_id=? AND c.archived=0 ORDER BY c.pos";

fn rows(c: &Connection, sql: &str, p: &[&dyn ToSql]) -> R<Vec<Value>> {
    let mut s = c.prepare(sql)?;
    let names: Vec<String> = s.column_names().iter().map(ToString::to_string).collect();
    let rows = s.query_map(p, |r| {
        let mut m = Map::new();
        for (i, n) in names.iter().enumerate() {
            m.insert(n.clone(), match r.get_ref(i)? {
                ValueRef::Integer(x) => json!(x), ValueRef::Real(x) => json!(x),
                ValueRef::Text(t) => json!(String::from_utf8_lossy(t)), _ => Value::Null });
        }
        Ok(Value::Object(m))
    })?;
    rows.collect::<Result<_, _>>().map_err(AppError::from)
}
fn exec(c: &Connection, sql: &str, p: &[&dyn ToSql]) -> R<()> { c.execute(sql, p)?; Ok(()) }
fn clean(s: String, max: usize) -> R<String> {
    let s = s.trim().to_string();
    if s.is_empty() || s.chars().count() > max { Err(format!("Text must be 1-{max} characters").into()) } else { Ok(s) }
}
fn log(c: &Connection, card: i64, t: &str) { let _ = c.execute("INSERT INTO activity(card_id,text) VALUES(?,?)", params![card, t]); }
fn json_to_sql(v: &Value) -> SV { match v {
    Value::Null => SV::Null, Value::Bool(b) => SV::Integer(i64::from(*b)),
    Value::Number(n) => if let Some(i) = n.as_i64() { SV::Integer(i) } else { SV::Real(n.as_f64().unwrap_or(0.0)) },
    Value::String(s) => SV::Text(s.clone()), o => SV::Text(o.to_string()) } }
fn dump(c: &Connection) -> R<Value> {
    let mut m = Map::new();
    for t in TABLES { m.insert(t.to_string(), Value::Array(rows(c, &format!("SELECT * FROM {t}"), &[])?)); }
    Ok(Value::Object(m))
}
fn load(c: &Connection, v: &Value) -> R<()> {
    if !v.is_object() { return Err("Not a Project Manager export".into()); }
    c.execute_batch("PRAGMA foreign_keys=OFF;BEGIN;")?;
    let r = (|| -> R<()> {
        for t in TABLES.iter().rev() { c.execute(&format!("DELETE FROM {t}"), [])?; }
        for t in TABLES {
            if let Some(rows) = v.get(t).and_then(|x| x.as_array()) {
                for row in rows {
                    let o = row.as_object().ok_or("bad row")?;
                    let keys: Vec<&String> = o.keys().collect();
                    if keys.is_empty() || keys.iter().any(|k| !k.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_')) { return Err("bad column name".into()); }
                    let sql = format!("INSERT INTO {t}({}) VALUES({})", keys.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(","), vec!["?"; keys.len()].join(","));
                    let vals: Vec<SV> = keys.iter().map(|k| json_to_sql(&o[*k])).collect();
                    c.execute(&sql, rusqlite::params_from_iter(vals))?;
                }
            }
        }
        Ok(())
    })();
    match r {
        Ok(()) => c.execute_batch("COMMIT;PRAGMA foreign_keys=ON;").map_err(AppError::from),
        Err(m) => { let _ = c.execute_batch("ROLLBACK;PRAGMA foreign_keys=ON;"); Err(m) }
    }
}
fn make_backup(c: &Connection, dir: &Path, tag: &str) -> R<PathBuf> {
    let d = dir.join("backups"); fs::create_dir_all(&d)?;
    let ts: String = c.query_row("SELECT strftime('%Y%m%d-%H%M%S','now')", [], |r| r.get(0))?;
    // `VACUUM INTO` refuses to overwrite, so two backups with the same tag in
    // one second need distinct names.
    let mut f = d.join(format!("backup-{ts}{tag}.db"));
    let mut n = 1;
    while f.exists() { f = d.join(format!("backup-{ts}{tag}-{n}.db")); n += 1; }
    c.execute("VACUUM INTO ?", [f.to_string_lossy().to_string()])?;
    Ok(f)
}
fn backup_names(dir: &Path) -> Vec<String> {
    // A missing backups folder just means "no backups yet".
    let Ok(entries) = fs::read_dir(dir.join("backups")) else { return Vec::new() };
    let mut v: Vec<String> = entries.filter_map(Result::ok).map(|x| x.file_name().to_string_lossy().to_string()).filter(|n| n.starts_with("backup-") && n.ends_with(".db")).collect();
    v.sort(); v.reverse(); v
}
fn open_it(p: &Path) -> R<()> {
    #[cfg(target_os = "windows")] let mut cmd = std::process::Command::new("explorer");
    #[cfg(target_os = "macos")] let mut cmd = std::process::Command::new("open");
    #[cfg(all(unix, not(target_os = "macos")))] let mut cmd = std::process::Command::new("xdg-open");
    cmd.arg(p).spawn()?; Ok(())
}
/// Creates a board with its lists and default labels. Callers wrap it in a transaction.
fn new_board(c: &Connection, ws: i64, name: &str, bg: &str, lists: &str) -> R<i64> {
    exec(c, "INSERT INTO boards(workspace_id,name,bg) VALUES(?,?,?)", params![ws, name, bg])?;
    let id = c.last_insert_rowid();
    let ls: Vec<&str> = if lists.is_empty() { vec!["Backlog", "In progress", "Done"] } else { lists.split(',').collect() };
    for (i, n) in ls.iter().enumerate() { exec(c, "INSERT INTO lists(board_id,name,pos) VALUES(?,?,?)", params![id, n.trim(), i as f64 + 1.0])?; }
    for (n, col) in [("Bug","#f87171"),("Idea","#fbbf24"),("Urgent","#fb923c"),("Research","#a78bfa"),("Content","#34d399"),("Design","#f472b6")] {
        exec(c, "INSERT INTO labels(board_id,name,color) VALUES(?,?,?)", params![id, n, col])?; }
    Ok(id)
}

#[tauri::command] fn workspaces(db: State<Db>) -> R<Vec<Value>> { rows(&db.conn(), "SELECT * FROM workspaces ORDER BY id", &[]) }
#[tauri::command] fn add_workspace(db: State<Db>, name: String, color: String, icon: String) -> R<()> {
    exec(&db.conn(), "INSERT INTO workspaces(name,color,icon) VALUES(?,?,?)", params![clean(name, 60)?, color, icon.chars().take(4).collect::<String>()]) }
#[tauri::command] fn edit_workspace(db: State<Db>, id: i64, name: String, color: String, icon: String) -> R<()> {
    exec(&db.conn(), "UPDATE workspaces SET name=?,color=?,icon=? WHERE id=?", params![clean(name, 60)?, color, icon.chars().take(4).collect::<String>(), id]) }
#[tauri::command] fn del_workspace(db: State<Db>, id: i64) -> R<()> { exec(&db.conn(), "DELETE FROM workspaces WHERE id=?", params![id]) }
#[tauri::command] fn boards(db: State<Db>, ws: i64) -> R<Vec<Value>> { rows(&db.conn(), "SELECT * FROM boards WHERE workspace_id=? ORDER BY id", &[&ws]) }
#[tauri::command] fn add_board(db: State<Db>, ws: i64, name: String, bg: String) -> R<i64> {
    let name = clean(name, 80)?;
    let c = db.conn(); let tx = c.unchecked_transaction()?;
    let id = new_board(&tx, ws, &name, &bg, "")?;
    tx.commit()?; Ok(id)
}
#[tauri::command] fn edit_board(db: State<Db>, id: i64, name: String, bg: String) -> R<()> { exec(&db.conn(), "UPDATE boards SET name=?,bg=? WHERE id=?", params![clean(name, 80)?, bg, id]) }
#[tauri::command] fn dup_board(db: State<Db>, id: i64) -> R<i64> {
    let c = db.conn(); let tx = c.unchecked_transaction()?; let c = &*tx;
    exec(c, "INSERT INTO boards(workspace_id,name,bg) SELECT workspace_id,name||' (copy)',bg FROM boards WHERE id=?", params![id])?;
    let n = c.last_insert_rowid();
    exec(c, "INSERT INTO lists(board_id,name,pos) SELECT ?,name,pos FROM lists WHERE board_id=?", params![n, id])?;
    exec(c, "INSERT INTO labels(board_id,name,color) SELECT ?,name,color FROM labels WHERE board_id=?", params![n, id])?;
    tx.commit()?; Ok(n)
}
#[tauri::command] fn del_board(db: State<Db>, id: i64) -> R<()> { exec(&db.conn(), "DELETE FROM boards WHERE id=?", params![id]) }
#[tauri::command] fn board(db: State<Db>, id: i64) -> R<Value> {
    let c = db.conn();
    Ok(json!({
        "board": rows(&c, "SELECT * FROM boards WHERE id=?", &[&id])?.into_iter().next(),
        "lists": rows(&c, "SELECT * FROM lists WHERE board_id=? ORDER BY pos", &[&id])?,
        "cards": rows(&c, CARDS_SQL, &[&id])?,
        "labels": rows(&c, "SELECT * FROM labels WHERE board_id=? ORDER BY id", &[&id])?
    }))
}
#[tauri::command] fn add_list(db: State<Db>, board: i64, name: String) -> R<()> {
    exec(&db.conn(), "INSERT INTO lists(board_id,name,pos) VALUES(?,?,COALESCE((SELECT MAX(pos)+1 FROM lists WHERE board_id=?),1))", params![board, clean(name, 80)?, board]) }
#[tauri::command] fn rename_list(db: State<Db>, id: i64, name: String) -> R<()> { exec(&db.conn(), "UPDATE lists SET name=? WHERE id=?", params![clean(name, 80)?, id]) }
#[tauri::command] fn move_list(db: State<Db>, id: i64, dir: i64) -> R<()> {
    let c = db.conn();
    let (b, p): (i64, f64) = c.query_row("SELECT board_id,pos FROM lists WHERE id=?", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let sql = if dir < 0 { "SELECT id,pos FROM lists WHERE board_id=? AND pos<? ORDER BY pos DESC LIMIT 1" } else { "SELECT id,pos FROM lists WHERE board_id=? AND pos>? ORDER BY pos ASC LIMIT 1" };
    let nb: Option<(i64, f64)> = c.query_row(sql, params![b, p], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    if let Some((oid, op)) = nb { exec(&c, "UPDATE lists SET pos=? WHERE id=?", params![op, id])?; exec(&c, "UPDATE lists SET pos=? WHERE id=?", params![p, oid])?; }
    Ok(())
}
#[tauri::command] fn del_list(db: State<Db>, id: i64) -> R<()> { exec(&db.conn(), "DELETE FROM lists WHERE id=?", params![id]) }
#[tauri::command] fn add_card(db: State<Db>, list: i64, title: String) -> R<()> {
    let c = db.conn(); let t = clean(title, 300)?;
    exec(&c, "INSERT INTO cards(list_id,title,pos) VALUES(?,?,COALESCE((SELECT MAX(pos)+1 FROM cards WHERE list_id=?),1))", params![list, t, list])?;
    log(&c, c.last_insert_rowid(), "Created"); Ok(())
}
#[tauri::command] fn move_card(db: State<Db>, id: i64, list: i64, pos: f64) -> R<()> {
    let c = db.conn();
    exec(&c, "UPDATE cards SET list_id=?,pos=?,updated=CURRENT_TIMESTAMP WHERE id=?", params![list, pos, id])?; log(&c, id, "Moved"); Ok(())
}
#[tauri::command] fn update_card(db: State<Db>, id: i64, title: String, description: String, due: Option<String>, start: Option<String>, priority: i64, recur: String, fields: String, est: i64) -> R<()> {
    if !["", "daily", "weekly", "monthly"].contains(&recur.as_str()) { return Err("Bad recurrence".into()); }
    let c = db.conn();
    exec(&c, "UPDATE cards SET title=?,description=?,due=?,start=?,priority=?,recur=?,fields=?,est=?,updated=CURRENT_TIMESTAMP WHERE id=?",
        params![clean(title, 300)?, description, due.filter(|d| !d.is_empty()), start.filter(|d| !d.is_empty()), priority.clamp(0, 3), recur, fields, est.max(0), id])
}
fn toggle_done_in(c: &Connection, id: i64) -> R<()> {
    let (recur, done): (String, i64) = c.query_row("SELECT recur,done FROM cards WHERE id=?", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let blocked: i64 = c.query_row("SELECT COUNT(*) FROM card_deps d JOIN cards x ON x.id=d.depends_on WHERE d.card_id=? AND x.done=0", [id], |r| r.get(0))?;
    if blocked > 0 && done == 0 { return Err("Blocked: finish its dependencies first".into()); }
    if done == 0 && !recur.is_empty() {
        let m = match recur.as_str() { "weekly" => "+7 days", "monthly" => "+1 month", _ => "+1 day" };
        exec(c, "UPDATE cards SET due=date(max(COALESCE(due,date('now')),date('now')),?),updated=CURRENT_TIMESTAMP WHERE id=?", params![m, id])?;
        exec(c, "UPDATE checklist_items SET done=0 WHERE card_id=?", params![id])?; log(c, id, "Completed - rescheduled (recurring)");
    } else {
        exec(c, "UPDATE cards SET done=1-done,updated=CURRENT_TIMESTAMP WHERE id=?", params![id])?; log(c, id, if done == 0 { "Marked done" } else { "Reopened" });
    }
    Ok(())
}
#[tauri::command] fn toggle_done(db: State<Db>, id: i64) -> R<()> { toggle_done_in(&db.conn(), id) }
#[tauri::command] fn dup_card(db: State<Db>, id: i64) -> R<()> {
    let c = db.conn(); let tx = c.unchecked_transaction()?; let c = &*tx;
    exec(c, "INSERT INTO cards(list_id,title,description,due,priority,pos,recur,fields) SELECT list_id,title||' (copy)',description,due,priority,pos+0.001,recur,fields FROM cards WHERE id=?", params![id])?;
    let n = c.last_insert_rowid();
    exec(c, "INSERT INTO checklist_items(card_id,text,done,pos) SELECT ?,text,0,pos FROM checklist_items WHERE card_id=?", params![n, id])?;
    exec(c, "INSERT INTO card_labels(card_id,label_id) SELECT ?,label_id FROM card_labels WHERE card_id=?", params![n, id])?;
    tx.commit()?; Ok(())
}
#[tauri::command] fn archive_card(db: State<Db>, id: i64) -> R<()> { exec(&db.conn(), "UPDATE cards SET archived=1,updated=CURRENT_TIMESTAMP WHERE id=?", params![id]) }
#[tauri::command] fn del_card(db: State<Db>, id: i64) -> R<()> { exec(&db.conn(), "DELETE FROM cards WHERE id=?", params![id]) }
#[tauri::command] fn card_detail(db: State<Db>, id: i64) -> R<Value> {
    let c = db.conn();
    let bsel = "(SELECT l2.board_id FROM cards c2 JOIN lists l2 ON l2.id=c2.list_id WHERE c2.id=?1)";
    Ok(json!({
        "card": rows(&c, "SELECT * FROM cards WHERE id=?", &[&id])?.into_iter().next(),
        "checklist": rows(&c, "SELECT * FROM checklist_items WHERE card_id=? ORDER BY pos,id", &[&id])?,
        "attachments": rows(&c, "SELECT id,name FROM attachments WHERE card_id=?", &[&id])?,
        "deps": rows(&c, "SELECT x.id,x.title,x.done FROM card_deps d JOIN cards x ON x.id=d.depends_on WHERE d.card_id=?", &[&id])?,
        "labels": rows(&c, "SELECT label_id FROM card_labels WHERE card_id=?", &[&id])?,
        "activity": rows(&c, "SELECT text,at FROM activity WHERE card_id=? ORDER BY id DESC LIMIT 30", &[&id])?,
        "boardLabels": rows(&c, &format!("SELECT * FROM labels WHERE board_id={bsel}"), &[&id])?,
        "others": rows(&c, &format!("SELECT c.id,c.title FROM cards c JOIN lists l ON l.id=c.list_id WHERE l.board_id={bsel} AND c.id<>?1 AND c.archived=0 ORDER BY c.title"), &[&id])?
    }))
}
#[tauri::command] fn add_check(db: State<Db>, card: i64, text: String) -> R<()> {
    exec(&db.conn(), "INSERT INTO checklist_items(card_id,text,pos) VALUES(?,?,COALESCE((SELECT MAX(pos)+1 FROM checklist_items WHERE card_id=?),1))", params![card, clean(text, 300)?, card]) }
#[tauri::command] fn toggle_check(db: State<Db>, id: i64) -> R<()> { exec(&db.conn(), "UPDATE checklist_items SET done=1-done WHERE id=?", params![id]) }
#[tauri::command] fn del_check(db: State<Db>, id: i64) -> R<()> { exec(&db.conn(), "DELETE FROM checklist_items WHERE id=?", params![id]) }
#[tauri::command] fn add_label(db: State<Db>, board: i64, name: String, color: String) -> R<()> {
    exec(&db.conn(), "INSERT INTO labels(board_id,name,color) VALUES(?,?,?)", params![board, clean(name.replace(['|', ';'], ""), 30)?, color]) }
#[tauri::command] fn del_label(db: State<Db>, id: i64) -> R<()> { exec(&db.conn(), "DELETE FROM labels WHERE id=?", params![id]) }
#[tauri::command] fn toggle_label(db: State<Db>, card: i64, label: i64) -> R<()> {
    let c = db.conn();
    if c.execute("DELETE FROM card_labels WHERE card_id=? AND label_id=?", params![card, label])? == 0 {
        exec(&c, "INSERT INTO card_labels(card_id,label_id) VALUES(?,?)", params![card, label])?; }
    Ok(())
}
#[tauri::command] fn add_dep(db: State<Db>, card: i64, dep: i64) -> R<()> {
    if card == dep { return Err("A card can't depend on itself".into()); }
    exec(&db.conn(), "INSERT OR IGNORE INTO card_deps(card_id,depends_on) VALUES(?,?)", params![card, dep]) }
#[tauri::command] fn del_dep(db: State<Db>, card: i64, dep: i64) -> R<()> { exec(&db.conn(), "DELETE FROM card_deps WHERE card_id=? AND depends_on=?", params![card, dep]) }
#[tauri::command] fn add_comment(db: State<Db>, card: i64, text: String) -> R<()> { log(&db.conn(), card, &format!("💬 {}", clean(text, 1000)?)); Ok(()) }
#[tauri::command] fn add_attachment(db: State<Db>, card: i64, name: String, data: String) -> R<()> {
    const MAX_BYTES: usize = 25_000_000;
    // Base64 inflates by 4/3; refuse early instead of allocating a huge buffer.
    if data.len() > MAX_BYTES / 3 * 4 + 4 { return Err("File too large (25 MB max)".into()); }
    let bytes = STANDARD.decode(data)?;
    if bytes.len() > MAX_BYTES { return Err("File too large (25 MB max)".into()); }
    let safe: String = name.chars().map(|ch| if ch.is_alphanumeric() || ch == '.' || ch == '-' || ch == '_' { ch } else { '_' }).collect();
    let dir = db.dir.join("attachments"); fs::create_dir_all(&dir)?;
    let c = db.conn();
    let stamp: i64 = c.query_row("SELECT CAST(strftime('%s','now') AS INTEGER)*1000+ABS(RANDOM())%1000", [], |r| r.get(0))?;
    let p = dir.join(format!("{stamp}-{safe}"));
    fs::write(&p, bytes)?;
    let saved = exec(&c, "INSERT INTO attachments(card_id,name,path) VALUES(?,?,?)", params![card, name, p.to_string_lossy().to_string()]);
    if saved.is_err() { let _ = fs::remove_file(&p); } // don't leave an orphan file behind
    saved
}
#[tauri::command] fn open_attachment(db: State<Db>, id: i64) -> R<()> {
    let p: String = db.conn().query_row("SELECT path FROM attachments WHERE id=?", [id], |r| r.get(0))?; open_it(Path::new(&p)) }
#[tauri::command] fn del_attachment(db: State<Db>, id: i64) -> R<()> {
    let c = db.conn();
    if let Ok(p) = c.query_row("SELECT path FROM attachments WHERE id=?", [id], |r| r.get::<_, String>(0)) { let _ = fs::remove_file(p); }
    exec(&c, "DELETE FROM attachments WHERE id=?", params![id])
}
#[tauri::command] fn save_template(db: State<Db>, card: i64, name: String) -> R<()> {
    let c = db.conn();
    let cd = rows(&c, "SELECT title,description,priority,recur,fields FROM cards WHERE id=?", &[&card])?.into_iter().next().ok_or("No such card")?;
    let ck: Vec<Value> = rows(&c, "SELECT text FROM checklist_items WHERE card_id=? ORDER BY pos,id", &[&card])?.into_iter().map(|r| r["text"].clone()).collect();
    let mut d = cd; d["checklist"] = json!(ck);
    exec(&c, "INSERT INTO templates(name,data) VALUES(?,?)", params![clean(name, 80)?, d.to_string()])
}
#[tauri::command] fn templates(db: State<Db>) -> R<Vec<Value>> { rows(&db.conn(), "SELECT id,name FROM templates ORDER BY name", &[]) }
#[tauri::command] fn del_template(db: State<Db>, id: i64) -> R<()> { exec(&db.conn(), "DELETE FROM templates WHERE id=?", params![id]) }
#[tauri::command] fn use_template(db: State<Db>, id: i64, list: i64) -> R<()> {
    let c = db.conn();
    let data: String = c.query_row("SELECT data FROM templates WHERE id=?", [id], |r| r.get(0))?;
    let t: Value = serde_json::from_str(&data)?;
    let tx = c.unchecked_transaction()?; let c = &*tx;
    exec(c, "INSERT INTO cards(list_id,title,description,priority,pos,recur,fields) VALUES(?,?,?,?,COALESCE((SELECT MAX(pos)+1 FROM cards WHERE list_id=?),1),?,?)",
        params![list, t["title"].as_str().unwrap_or("Untitled"), t["description"].as_str().unwrap_or(""), t["priority"].as_i64().unwrap_or(0), list, t["recur"].as_str().unwrap_or(""), t["fields"].as_str().unwrap_or("")])?;
    let n = c.last_insert_rowid();
    if let Some(a) = t["checklist"].as_array() { for (i, s) in a.iter().enumerate() {
        exec(c, "INSERT INTO checklist_items(card_id,text,pos) VALUES(?,?,?)", params![n, s.as_str().unwrap_or(""), i as f64])?; } }
    tx.commit()?; Ok(())
}
#[tauri::command] fn calendar(db: State<Db>, from: String, to: String) -> R<Vec<Value>> {
    rows(&db.conn(), "SELECT c.id,c.title,c.due,c.done,c.priority,b.name AS board FROM cards c JOIN lists l ON l.id=c.list_id JOIN boards b ON b.id=l.board_id WHERE c.archived=0 AND c.due BETWEEN ? AND ? ORDER BY c.due", &[&from, &to]) }
#[tauri::command] fn search(db: State<Db>, text: String) -> R<Vec<Value>> {
    let like = format!("%{}%", text.replace('%', ""));
    rows(&db.conn(), "SELECT c.id,c.title,c.due,b.id AS board_id,b.name AS board FROM cards c JOIN lists l ON l.id=c.list_id JOIN boards b ON b.id=l.board_id WHERE c.archived=0 AND (c.title LIKE ?1 OR c.description LIKE ?1 OR c.fields LIKE ?1) LIMIT 50", &[&like]) }
#[tauri::command] fn dashboard(db: State<Db>, today: String) -> R<Value> {
    let c = db.conn();
    let ids: Vec<i64> = setting(&c, "recent").unwrap_or_default().split(',').filter_map(|s| s.parse().ok()).collect();
    let mut rb = if ids.is_empty() { vec![] } else { rows(&c, &format!("SELECT id AS board_id,name AS board FROM boards WHERE id IN ({})", ids.iter().map(ToString::to_string).collect::<Vec<_>>().join(",")), &[])? };
    rb.sort_by_key(|r| ids.iter().position(|i| Some(*i) == r["board_id"].as_i64()));
    let base = "SELECT c.id,c.title,c.due,b.id AS board_id,b.name AS board FROM cards c JOIN lists l ON l.id=c.list_id JOIN boards b ON b.id=l.board_id WHERE c.archived=0 AND c.done=0 AND c.due IS NOT NULL";
    Ok(json!({
        "overdue": rows(&c, &format!("{base} AND c.due<? ORDER BY c.due"), &[&today])?,
        "today": rows(&c, &format!("{base} AND c.due=? ORDER BY c.priority DESC"), &[&today])?,
        "upcoming": rows(&c, &format!("{base} AND c.due>? ORDER BY c.due LIMIT 15"), &[&today])?,
        "recent": rows(&c, "SELECT c.id,c.title,b.id AS board_id,b.name AS board FROM cards c JOIN lists l ON l.id=c.list_id JOIN boards b ON b.id=l.board_id WHERE c.archived=0 ORDER BY c.updated DESC LIMIT 8", &[])?,
        "inbox": rows(&c, "SELECT * FROM inbox ORDER BY id DESC", &[])?,
        "favs": rows(&c, "SELECT id AS board_id,name AS board FROM boards WHERE fav=1 ORDER BY name", &[])?,
        "recent_boards": rb,
        "milestones": rows(&c, "SELECT m.*,b.name AS board,b.id AS board_id FROM milestones m JOIN boards b ON b.id=m.board_id WHERE m.done=0 ORDER BY m.due LIMIT 10", &[])?,
        "progress": rows(&c, "SELECT b.id AS board_id,b.name AS board,COUNT(c.id) AS total,COALESCE(SUM(c.done),0) AS done FROM boards b LEFT JOIN lists l ON l.board_id=b.id LEFT JOIN cards c ON c.list_id=l.id AND c.archived=0 GROUP BY b.id ORDER BY total DESC LIMIT 12", &[])?
    }))
}
#[tauri::command] fn add_inbox(db: State<Db>, text: String) -> R<()> { exec(&db.conn(), "INSERT INTO inbox(text) VALUES(?)", params![clean(text, 500)?]) }
#[tauri::command] fn del_inbox(db: State<Db>, id: i64) -> R<()> { exec(&db.conn(), "DELETE FROM inbox WHERE id=?", params![id]) }
#[tauri::command] fn settings(db: State<Db>) -> R<Vec<Value>> { rows(&db.conn(), "SELECT * FROM settings", &[]) }
#[tauri::command] fn set_setting(db: State<Db>, key: String, value: String) -> R<()> { exec(&db.conn(), "INSERT OR REPLACE INTO settings(key,value) VALUES(?,?)", params![key, value]) }
#[tauri::command] fn export_file(db: State<Db>) -> R<String> {
    let c = db.conn();
    let ts: String = c.query_row("SELECT strftime('%Y%m%d-%H%M%S','now')", [], |r| r.get(0))?;
    let dir = db.dir.join("exports"); fs::create_dir_all(&dir)?;
    let f = dir.join(format!("project-manager-{ts}.json"));
    fs::write(&f, serde_json::to_string_pretty(&dump(&c)?)?)?;
    let _ = open_it(&dir); Ok(f.to_string_lossy().to_string())
}
#[tauri::command] fn import_json(db: State<Db>, text: String) -> R<()> {
    let v: Value = serde_json::from_str(&text)?;
    let c = db.conn(); make_backup(&c, &db.dir, "-pre-import")?; load(&c, &v)
}
#[tauri::command] fn backup(db: State<Db>) -> R<String> { Ok(make_backup(&db.conn(), &db.dir, "")?.to_string_lossy().to_string()) }
#[tauri::command] fn backups(db: State<Db>) -> Vec<String> { backup_names(&db.dir) }
#[tauri::command] fn restore(db: State<Db>, name: String) -> R<()> {
    if !backup_names(&db.dir).contains(&name) { return Err("Unknown backup".into()); }
    let c = db.conn(); make_backup(&c, &db.dir, "-pre-restore")?;
    let other = Connection::open(db.dir.join("backups").join(&name))?;
    load(&c, &dump(&other)?)
}
#[tauri::command] fn open_data_folder(db: State<Db>) -> R<()> { open_it(&db.dir) }
/// (workspace name, icon, colour, [(board name, comma-separated lists)])
type Seed<'a> = (&'a str, &'a str, &'a str, &'a [(&'a str, &'a str)]);
#[tauri::command] fn seed(db: State<Db>) -> R<()> {
    let c = db.conn(); let tx = c.unchecked_transaction()?;
    let s: &[Seed] = &[
        ("Software Engineering", "💻", "#6c8cff", &[("Projects", ""), ("Debugging & Experiments", "Inbox,Investigating,Fixed")]),
        ("Cybersecurity", "🛡️", "#ef4444", &[("Learning Resources", "To read,Reading,Notes done"), ("Research & Experiments", "Ideas,Lab,Write-up,Done")]),
        ("Web Development", "🌐", "#22d3ee", &[("Websites", "Backlog,Building,Deployed,Maintenance")]),
        ("Content Creation", "🎬", "#f59e0b", &[("YouTube Pipeline", "Ideas,Scripting,Filming,Editing,Scheduled,Published"), ("Social Media", "Ideas,Drafted,Scheduled,Posted")]),
        ("Game Development", "🎮", "#a855f7", &[("Game Dev", "Concepts,Todo,In progress,Testing,Released")]),
        ("Creative Projects", "🎨", "#ec4899", &[("VTuber & Modelling", "Ideas,Design,Modelling,Rigging,Done"), ("Branding & Assets", "")]),
        ("Education", "📚", "#10b981", &[("Courses & Certs", "Planned,Studying,Completed"), ("Study Plan", "")]),
        ("Personal", "🏠", "#94a3b8", &[("Tasks", "To do,Today,Waiting,Done"), ("Deadlines & Documents", "")]),
    ];
    for (n, ic, col, bs) in s {
        exec(&tx, "INSERT INTO workspaces(name,color,icon) VALUES(?,?,?)", params![n, col, ic])?;
        let ws = tx.last_insert_rowid();
        for (bn, ls) in *bs { new_board(&tx, ws, bn, "#1f2937", ls)?; }
    }
    tx.commit()?; Ok(())
}

fn setting(c: &Connection, k: &str) -> Option<String> { c.query_row("SELECT value FROM settings WHERE key=?", [k], |r| r.get(0)).ok() }
fn put_setting(c: &Connection, k: &str, v: &str) -> R<()> { exec(c, "INSERT OR REPLACE INTO settings(key,value) VALUES(?,?)", params![k, v]) }
fn fnv1a(s: &str) -> String { let mut h: u64 = 0xcbf2_9ce4_8422_2325; for b in s.bytes() { h ^= u64::from(b); h = h.wrapping_mul(0x0100_0000_01b3); } format!("{h:016x}") }
fn local_key(k: &str) -> bool { k.starts_with("sync_") || k.starts_with("notify") || k == "last_notified" || k == "recent" }
fn base_name(p: &str) -> &str { p.rsplit(['/', '\\']).next().unwrap_or(p) }
fn sync_dump(c: &Connection) -> R<Value> {
    let mut d = dump(c)?;
    if let Some(a) = d["settings"].as_array_mut() { a.retain(|r| !local_key(r["key"].as_str().unwrap_or(""))); }
    if let Some(a) = d["attachments"].as_array_mut() { for r in a.iter_mut() { let b = base_name(r["path"].as_str().unwrap_or("")).to_string(); r["path"] = json!(b); } }
    Ok(d)
}
fn sync_core(c: &Connection, app: &Path, mode: &str) -> R<String> {
    let dir = PathBuf::from(setting(c, "sync_dir").ok_or("Set a sync folder first")?);
    fs::create_dir_all(dir.join("attachments"))?;
    fs::create_dir_all(app.join("attachments"))?;
    let file = dir.join("command-centre-sync.json");
    let local = sync_dump(c)?; let lh = fnv1a(&local.to_string());
    let last = setting(c, "sync_hash").unwrap_or_default();
    let remote: Option<(Value, String)> = if file.exists() {
        let v: Value = serde_json::from_str(&fs::read_to_string(&file)?).map_err(|m| format!("Sync file unreadable: {m}"))?;
        let d = v.get("data").cloned().ok_or("Sync file has no data")?; let h = fnv1a(&d.to_string()); Some((d, h))
    } else { None };
    let empty_local = local["workspaces"].as_array().is_none_or(Vec::is_empty);
    let action = match (mode, &remote) {
        ("pull", Some(_)) => "pull",
        ("pull", None) => return Err("Nothing to pull yet".into()),
        ("push", _) | (_, None) => "push",
        (_, Some((_, rh))) => if *rh == lh { "same" } else if last.is_empty() && empty_local { "pull" } else if *rh == last { "push" } else if lh == last { "pull" } else { "conflict" },
    };
    match action {
        "same" => { put_setting(c, "sync_hash", &lh)?; Ok("same".into()) }
        "push" => {
            for r in rows(c, "SELECT path FROM attachments", &[])? { if let Some(p) = r["path"].as_str() { let _ = fs::copy(p, dir.join("attachments").join(base_name(p))); } }
            let ts: String = c.query_row("SELECT strftime('%Y-%m-%d %H:%M:%S','now')", [], |r| r.get(0))?;
            let tmp = dir.join("command-centre-sync.json.tmp");
            fs::write(&tmp, json!({"app": "command-centre", "saved_at": ts, "data": local}).to_string())?;
            fs::rename(&tmp, &file)?;
            put_setting(c, "sync_hash", &lh)?; Ok("pushed".into())
        }
        "pull" => {
            let (d, rh) = remote.ok_or("Nothing to pull")?;
            make_backup(c, app, "-pre-sync")?;
            let keep = rows(c, "SELECT key,value FROM settings WHERE key LIKE 'sync\\_%' ESCAPE '\\' OR key LIKE 'notify%' OR key='last_notified'", &[])?;
            load(c, &d)?;
            for r in rows(c, "SELECT id,path FROM attachments", &[])? {
                let n = base_name(r["path"].as_str().unwrap_or("")).to_string();
                let np = app.join("attachments").join(&n);
                let _ = fs::copy(dir.join("attachments").join(&n), &np);
                exec(c, "UPDATE attachments SET path=? WHERE id=?", params![np.to_string_lossy().to_string(), r["id"].as_i64().unwrap_or(0)])?;
            }
            for r in keep { put_setting(c, r["key"].as_str().unwrap_or(""), r["value"].as_str().unwrap_or(""))?; }
            put_setting(c, "sync_hash", &rh)?; Ok("pulled".into())
        }
        _ => Ok("conflict".into()),
    }
}
#[tauri::command] fn sync_set(db: State<Db>, dir: String) -> R<()> {
    let d = dir.trim().to_string(); let c = db.conn();
    if d.is_empty() { exec(&c, "DELETE FROM settings WHERE key IN ('sync_dir','sync_hash')", &[]) } else { fs::create_dir_all(&d)?; put_setting(&c, "sync_dir", &d) }
}
#[tauri::command] fn sync_now(db: State<Db>, mode: String) -> R<String> { let c = db.conn(); sync_core(&c, &db.dir, &mode) }

fn notify_check(app: &tauri::AppHandle, force: bool) -> R<()> {
    let st = app.state::<Db>(); let c = st.conn();
    let (hour_now, today): (i64, String) = c.query_row("SELECT CAST(strftime('%H','now','localtime') AS INTEGER),date('now','localtime')", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    if !force {
        if setting(&c, "notify").as_deref() == Some("0") { return Ok(()); }
        let hour: i64 = setting(&c, "notify_hour").and_then(|h| h.parse().ok()).unwrap_or(9);
        if hour_now < hour || setting(&c, "last_notified").as_deref() == Some(today.as_str()) { return Ok(()); }
    }
    let n = |sql: &str| -> R<i64> { Ok(c.query_row(sql, params![today], |r| r.get(0))?) };
    let over = n("SELECT COUNT(*) FROM cards WHERE archived=0 AND done=0 AND due<?")?;
    let due = n("SELECT COUNT(*) FROM cards WHERE archived=0 AND done=0 AND due=?")?;
    let ms = n("SELECT COUNT(*) FROM milestones WHERE done=0 AND due<=?")?;
    if over + due + ms == 0 && !force { return put_setting(&c, "last_notified", &today); }
    let titles: Vec<String> = rows(&c, "SELECT title FROM cards WHERE archived=0 AND done=0 AND due<=? ORDER BY due LIMIT 3", &[&today])?.into_iter().map(|r| r["title"].as_str().unwrap_or("").to_string()).collect();
    let body = format!("{over} overdue · {due} due today{}\n{}", if ms > 0 { format!(" · {ms} milestone(s)") } else { String::new() }, titles.join(", "));
    app.notification().builder().title("Project Manager").body(body).show()?;
    if !force { put_setting(&c, "last_notified", &today)?; }
    Ok(())
}
#[tauri::command] fn test_notify(app: tauri::AppHandle) -> R<()> { notify_check(&app, true) }

#[tauri::command] fn archived(db: State<Db>) -> R<Vec<Value>> {
    rows(&db.conn(), "SELECT c.id,c.title,c.due,b.id AS board_id,b.name AS board,l.name AS list FROM cards c JOIN lists l ON l.id=c.list_id JOIN boards b ON b.id=l.board_id WHERE c.archived=1 ORDER BY c.updated DESC LIMIT 300", &[]) }
#[tauri::command] fn unarchive(db: State<Db>, id: i64) -> R<()> { exec(&db.conn(), "UPDATE cards SET archived=0,updated=CURRENT_TIMESTAMP WHERE id=?", params![id]) }
#[tauri::command] fn milestones(db: State<Db>, board: i64) -> R<Vec<Value>> { rows(&db.conn(), "SELECT * FROM milestones WHERE board_id=? ORDER BY due", &[&board]) }
#[tauri::command] fn add_milestone(db: State<Db>, board: i64, name: String, due: String) -> R<()> {
    if due.len() != 10 { return Err("Pick a date".into()); }
    exec(&db.conn(), "INSERT INTO milestones(board_id,name,due) VALUES(?,?,?)", params![board, clean(name, 100)?, due]) }
#[tauri::command] fn toggle_milestone(db: State<Db>, id: i64) -> R<()> { exec(&db.conn(), "UPDATE milestones SET done=1-done WHERE id=?", params![id]) }
#[tauri::command] fn del_milestone(db: State<Db>, id: i64) -> R<()> { exec(&db.conn(), "DELETE FROM milestones WHERE id=?", params![id]) }
#[tauri::command] fn calendar_ms(db: State<Db>, from: String, to: String) -> R<Vec<Value>> {
    rows(&db.conn(), "SELECT m.*,b.name AS board FROM milestones m JOIN boards b ON b.id=m.board_id WHERE m.due BETWEEN ? AND ? ORDER BY m.due", &[&from, &to]) }
#[tauri::command] fn timeline(db: State<Db>, board: i64) -> R<Value> {
    let c = db.conn();
    Ok(json!({
        "cards": rows(&c, "SELECT c.id,c.title,c.done,COALESCE(NULLIF(c.start,''),date(c.created)) AS start,c.due FROM cards c JOIN lists l ON l.id=c.list_id WHERE l.board_id=? AND c.archived=0 AND c.due IS NOT NULL ORDER BY start,c.due", &[&board])?,
        "milestones": rows(&c, "SELECT * FROM milestones WHERE board_id=? ORDER BY due", &[&board])?
    }))
}
#[tauri::command] fn filters(db: State<Db>) -> R<Vec<Value>> { rows(&db.conn(), "SELECT * FROM filters ORDER BY name", &[]) }
#[tauri::command] fn save_filter(db: State<Db>, name: String, data: String) -> R<()> { exec(&db.conn(), "INSERT INTO filters(name,data) VALUES(?,?)", params![clean(name, 60)?, data]) }
#[tauri::command] fn del_filter(db: State<Db>, id: i64) -> R<()> { exec(&db.conn(), "DELETE FROM filters WHERE id=?", params![id]) }

#[tauri::command] fn set_list_color(db: State<Db>, id: i64, color: String) -> R<()> { exec(&db.conn(), "UPDATE lists SET color=? WHERE id=?", params![color, id]) }
#[tauri::command] fn set_list_pos(db: State<Db>, id: i64, pos: f64) -> R<()> { exec(&db.conn(), "UPDATE lists SET pos=? WHERE id=?", params![pos, id]) }
#[tauri::command] fn archive_cards(db: State<Db>, list: i64, done_only: bool) -> R<()> {
    exec(&db.conn(), "UPDATE cards SET archived=1,updated=CURRENT_TIMESTAMP WHERE list_id=? AND archived=0 AND (?=0 OR done=1)", params![list, i64::from(done_only)]) }
#[tauri::command] fn toggle_fav(db: State<Db>, id: i64) -> R<()> { exec(&db.conn(), "UPDATE boards SET fav=1-fav WHERE id=?", params![id]) }
#[tauri::command] fn timer_toggle(db: State<Db>, id: i64) -> R<()> {
    exec(&db.conn(), "UPDATE cards SET spent=spent+CASE WHEN timer>0 THEN CAST(strftime('%s','now') AS INTEGER)-timer ELSE 0 END,timer=CASE WHEN timer>0 THEN 0 ELSE CAST(strftime('%s','now') AS INTEGER) END WHERE id=?", params![id]) }
#[tauri::command] fn touch_board(db: State<Db>, id: i64) -> R<()> {
    let c = db.conn(); let me = id.to_string();
    let mut v: Vec<String> = setting(&c, "recent").unwrap_or_default().split(',').filter(|s| !s.is_empty() && *s != me).map(String::from).collect();
    v.insert(0, me); v.truncate(6); put_setting(&c, "recent", &v.join(","))
}
#[tauri::command] fn notify_text(app: tauri::AppHandle, title: String, body: String) -> R<()> { app.notification().builder().title(title).body(body).show().map_err(AppError::from) }
#[tauri::command] fn export_text(db: State<Db>, name: String, text: String) -> R<String> {
    let safe: String = name.chars().map(|ch| if ch.is_alphanumeric() || ch == '-' || ch == '_' || ch == '.' { ch } else { '_' }).collect();
    if safe.is_empty() || safe.chars().all(|ch| ch == '.') { return Err("Invalid file name".into()); }
    let dir = db.dir.join("exports"); fs::create_dir_all(&dir)?;
    let f = dir.join(safe); fs::write(&f, text)?; let _ = open_it(&dir); Ok(f.to_string_lossy().to_string())
}

#[tauri::command] fn set_priority(db: State<Db>, id: i64, priority: i64) -> R<()> { exec(&db.conn(), "UPDATE cards SET priority=?,updated=CURRENT_TIMESTAMP WHERE id=?", params![priority.clamp(0, 3), id]) }
#[tauri::command] fn set_due(db: State<Db>, id: i64, due: Option<String>) -> R<()> { exec(&db.conn(), "UPDATE cards SET due=?,updated=CURRENT_TIMESTAMP WHERE id=?", params![due.filter(|d| !d.is_empty()), id]) }
#[tauri::command] fn ws_lists(db: State<Db>, ws: i64) -> R<Vec<Value>> {
    rows(&db.conn(), "SELECT l.id,l.name AS list,b.name AS board FROM lists l JOIN boards b ON b.id=l.board_id WHERE b.workspace_id=? ORDER BY b.id,l.pos LIMIT 80", &[&ws]) }

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .setup(|app| {
            let dir = app.path().app_data_dir()?;
            fs::create_dir_all(&dir)?;
            let c = Connection::open(dir.join("data.db"))?;
            c.execute_batch(include_str!("schema.sql"))?;
            for m in ["ALTER TABLE cards ADD COLUMN done INTEGER NOT NULL DEFAULT 0", "ALTER TABLE cards ADD COLUMN recur TEXT NOT NULL DEFAULT ''", "ALTER TABLE cards ADD COLUMN fields TEXT NOT NULL DEFAULT ''", "ALTER TABLE cards ADD COLUMN start TEXT", "ALTER TABLE lists ADD COLUMN color TEXT NOT NULL DEFAULT ''", "ALTER TABLE boards ADD COLUMN fav INTEGER NOT NULL DEFAULT 0", "ALTER TABLE cards ADD COLUMN est INTEGER NOT NULL DEFAULT 0", "ALTER TABLE cards ADD COLUMN spent INTEGER NOT NULL DEFAULT 0", "ALTER TABLE cards ADD COLUMN timer INTEGER NOT NULL DEFAULT 0"] { let _ = c.execute(m, []); }
            let _ = make_backup(&c, &dir, "-auto");
            for old in backup_names(&dir).into_iter().skip(20) { let _ = fs::remove_file(dir.join("backups").join(old)); }
            app.manage(Db { conn: Mutex::new(c), dir });
            let h = app.handle().clone();
            std::thread::spawn(move || loop {
                if let Err(err) = notify_check(&h, false) { eprintln!("notification check failed: {err}"); }
                std::thread::sleep(std::time::Duration::from_mins(5));
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![workspaces, add_workspace, edit_workspace, del_workspace, boards, add_board, edit_board, dup_board, del_board, board,
            add_list, rename_list, move_list, del_list, add_card, move_card, update_card, toggle_done, dup_card, archive_card, del_card, card_detail,
            add_check, toggle_check, del_check, add_label, del_label, toggle_label, add_dep, del_dep, add_comment, add_attachment, open_attachment, del_attachment,
            save_template, templates, del_template, use_template, calendar, search, dashboard, add_inbox, del_inbox, settings, set_setting,
            export_file, import_json, backup, backups, restore, open_data_folder, seed, archived, unarchive, milestones, add_milestone, toggle_milestone, del_milestone, calendar_ms, timeline, filters, save_filter, del_filter, sync_set, sync_now, test_notify, set_list_color, set_list_pos, archive_cards, toggle_fav, timer_toggle, touch_board, notify_text, export_text, set_priority, set_due, ws_lists])
        .run(tauri::generate_context!())
        .expect("error while running app");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("schema.sql")).unwrap();
        c
    }

    /// One workspace, one board (3 default lists), returns (board id, first list id).
    fn board(c: &Connection) -> (i64, i64) {
        exec(c, "INSERT INTO workspaces(name) VALUES('W')", &[]).unwrap();
        let b = new_board(c, c.last_insert_rowid(), "B", "#000", "").unwrap();
        let l = c.query_row("SELECT MIN(id) FROM lists WHERE board_id=?", [b], |r| r.get(0)).unwrap();
        (b, l)
    }

    fn card(c: &Connection, list: i64, title: &str) -> i64 {
        exec(c, "INSERT INTO cards(list_id,title,pos) VALUES(?,?,1)", params![list, title]).unwrap();
        c.last_insert_rowid()
    }

    fn count(c: &Connection, sql: &str) -> i64 { c.query_row(sql, [], |r| r.get(0)).unwrap() }

    #[test]
    fn clean_trims_and_enforces_bounds() {
        assert_eq!(clean("  hi  ".into(), 5).unwrap(), "hi");
        assert!(clean("   ".into(), 5).is_err());
        assert!(clean("abcdef".into(), 5).is_err());
        // limits count characters, not bytes
        assert!(clean("ééééé".into(), 5).is_ok());
    }

    #[test]
    fn fnv1a_matches_reference_vectors() {
        assert_eq!(fnv1a(""), "cbf29ce484222325");
        assert_eq!(fnv1a("a"), "af63dc4c8601ec8c");
    }

    #[test]
    fn base_name_handles_both_separators() {
        assert_eq!(base_name(r"C:\data\attachments\1-a.png"), "1-a.png");
        assert_eq!(base_name("/home/u/attachments/1-a.png"), "1-a.png");
        assert_eq!(base_name("plain.txt"), "plain.txt");
    }

    #[test]
    fn errors_serialize_as_plain_strings_for_the_ui() {
        let err = AppError::from("Pick a date");
        assert_eq!(serde_json::to_string(&err).unwrap(), "\"Pick a date\"");
    }

    #[test]
    fn new_board_creates_default_lists_and_labels() {
        let c = mem();
        board(&c);
        assert_eq!(count(&c, "SELECT COUNT(*) FROM lists"), 3);
        assert_eq!(count(&c, "SELECT COUNT(*) FROM labels"), 6);
    }

    #[test]
    fn toggle_done_blocks_until_dependencies_finish() {
        let c = mem();
        let (_, l) = board(&c);
        let (a, b) = (card(&c, l, "a"), card(&c, l, "b"));
        exec(&c, "INSERT INTO card_deps(card_id,depends_on) VALUES(?,?)", params![b, a]).unwrap();

        assert!(toggle_done_in(&c, b).is_err(), "b depends on unfinished a");
        toggle_done_in(&c, a).unwrap();
        toggle_done_in(&c, b).unwrap();
        assert_eq!(count(&c, "SELECT COUNT(*) FROM cards WHERE done=1"), 2);
        toggle_done_in(&c, b).unwrap(); // reopening is always allowed
        assert_eq!(count(&c, &format!("SELECT done FROM cards WHERE id={b}")), 0);
    }

    #[test]
    fn toggle_done_reschedules_recurring_cards_instead_of_closing_them() {
        let c = mem();
        let (_, l) = board(&c);
        let id = card(&c, l, "weekly");
        exec(&c, "UPDATE cards SET recur='weekly', due='2000-01-01' WHERE id=?", params![id]).unwrap();
        let item = |done| exec(&c, "INSERT INTO checklist_items(card_id,text,done,pos) VALUES(?,'x',?,0)", params![id, done]).unwrap();
        item(1);

        toggle_done_in(&c, id).unwrap();
        assert_eq!(count(&c, "SELECT done FROM cards"), 0, "stays open");
        assert!(count(&c, "SELECT due > date('now') FROM cards") == 1, "pushed into the future");
        assert_eq!(count(&c, "SELECT done FROM checklist_items"), 0, "checklist reset");
    }

    #[test]
    fn dump_then_load_round_trips_all_tables() {
        let src = mem();
        let (_, l) = board(&src);
        card(&src, l, "keep me");
        let snapshot = dump(&src).unwrap();

        let dst = mem();
        load(&dst, &snapshot).unwrap();
        assert_eq!(dump(&dst).unwrap(), snapshot);
    }

    #[test]
    fn load_rolls_back_and_keeps_existing_data_on_bad_input() {
        let c = mem();
        let (_, l) = board(&c);
        card(&c, l, "survivor");

        let bad = json!({ "workspaces": [{ "id": 1, "name": "x", "evil); DROP TABLE cards;--": 1 }] });
        assert!(load(&c, &bad).is_err());
        assert!(load(&c, &json!([1, 2])).is_err());
        assert_eq!(count(&c, "SELECT COUNT(*) FROM cards"), 1, "original data intact");
        assert_eq!(count(&c, "PRAGMA foreign_keys"), 1, "foreign keys re-enabled after failure");
    }

    #[test]
    fn deleting_a_board_cascades() {
        let c = mem();
        let (b, l) = board(&c);
        card(&c, l, "gone soon");
        exec(&c, "DELETE FROM boards WHERE id=?", params![b]).unwrap();
        assert_eq!(count(&c, "SELECT COUNT(*) FROM cards") + count(&c, "SELECT COUNT(*) FROM lists"), 0);
    }

    fn sync_db(dir: &Path, name: &str) -> Connection {
        let c = mem();
        let local = dir.join(name);
        fs::create_dir_all(&local).unwrap();
        put_setting(&c, "sync_dir", dir.join("shared").to_str().unwrap()).unwrap();
        c
    }

    #[test]
    fn sync_pushes_pulls_and_detects_conflicts() {
        let tmp = tempfile::tempdir().unwrap();
        let (app_a, app_b) = (tmp.path().join("a"), tmp.path().join("b"));
        let a = sync_db(tmp.path(), "a");
        let b = sync_db(tmp.path(), "b");
        let rename = |c: &Connection, n: &str| exec(c, "UPDATE workspaces SET name=?", params![n]).unwrap();

        board(&a);
        assert_eq!(sync_core(&a, &app_a, "auto").unwrap(), "pushed");
        assert_eq!(sync_core(&a, &app_a, "auto").unwrap(), "same");

        // A fresh, empty device adopts the shared data.
        assert_eq!(sync_core(&b, &app_b, "auto").unwrap(), "pulled");
        assert_eq!(count(&b, "SELECT COUNT(*) FROM boards"), 1);

        // Edit on one side only: it is pushed, then the other side pulls it.
        rename(&a, "A1");
        assert_eq!(sync_core(&a, &app_a, "auto").unwrap(), "pushed");
        assert_eq!(sync_core(&b, &app_b, "auto").unwrap(), "pulled");

        // Edits on both sides: neither silently wins.
        rename(&a, "A2");
        rename(&b, "B2");
        assert_eq!(sync_core(&a, &app_a, "auto").unwrap(), "pushed");
        assert_eq!(sync_core(&b, &app_b, "auto").unwrap(), "conflict");
    }

    #[test]
    fn backups_with_the_same_tag_in_one_second_do_not_collide() {
        let tmp = tempfile::tempdir().unwrap();
        let c = mem();
        let first = make_backup(&c, tmp.path(), "-t").unwrap();
        let second = make_backup(&c, tmp.path(), "-t").unwrap();
        assert_ne!(first, second);
        assert_eq!(backup_names(tmp.path()).len(), 2);
    }

    #[test]
    fn sync_pull_without_remote_file_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let c = sync_db(tmp.path(), "a");
        assert!(sync_core(&c, &tmp.path().join("a"), "pull").is_err());
    }
}
