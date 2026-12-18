//! Notificações do Windows capturadas em segundo plano (sem depender de MSIX).
//!
//! No Windows, verifica a cada 600 ms o cabeçalho de `wpndatabase.db-shm`
//! (ou metadados de `-wal`/`.db` se `-shm` não existir, sem abrir o SQLite
//! quando nada mudou) e lê o delta do `wpndatabase.db` usando a
//! `winsqlite3.dll` nativa do sistema em modo leitura.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// Limite máximo de notificações mantidas na fila interna.
const MAX_QUEUE: usize = 10;

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub struct Notification {
    pub id: u64,
    pub app: String,
    pub aumid: String,
    pub title: String,
    pub body: String,
    pub url: Option<String>,
}

type WakeCallback = Box<dyn Fn() + Send>;

static QUEUE: Mutex<VecDeque<Notification>> = Mutex::new(VecDeque::new());
static STARTED: AtomicBool = AtomicBool::new(false);
static WAKE: Mutex<Option<WakeCallback>> = Mutex::new(None);
static NEXT_EXTERNAL_ID: AtomicU64 = AtomicU64::new(1_000_000_000);

fn notify_wake() {
    if let Ok(guard) = WAKE.lock() {
        if let Some(wake) = guard.as_ref() {
            wake();
        }
    }
}

/// Enfileira uma notificação externa (ex.: extensão do navegador) e acorda a interface.
#[allow(dead_code)]
pub fn push_external(app: String, title: String, body: String, url: Option<String>) {
    let id = NEXT_EXTERNAL_ID.fetch_add(1, Ordering::Relaxed);
    crate::perf::line(format!("notif: external #{id} {app} — {title}"));
    enqueue(Notification { id, app, aumid: String::new(), title, body, url });
    notify_wake();
}

/// Inicia a thread de fundo que escuta novas notificações do Windows.
/// `wake` acorda a interface sempre que uma nova notificação entra na fila.
#[allow(dead_code)]
pub fn start(wake: impl Fn() + Send + 'static) {
    if let Ok(mut guard) = WAKE.lock() {
        *guard = Some(Box::new(wake));
    }
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let spawned = std::thread::Builder::new().name("islandbar-notif".into()).stack_size(256 * 1024).spawn(move || {
        if std::env::var_os("ISLANDBAR_DEBUG_NOTIF").is_some() {
            std::thread::sleep(Duration::from_millis(800));
            enqueue(Notification {
                id: 1,
                app: "WhatsApp".into(),
                aumid: "WhatsApp".into(),
                title: "Lucas".into(),
                body: "Bora jogar uma partida agora? Ja estou no Discord te esperando.".into(),
                url: None,
            });
            notify_wake();
            return;
        }
        #[cfg(windows)]
        win::watch_loop(notify_wake);
    });
    if let Err(err) = spawned {
        crate::perf::line(format!("notifications: could not start thread ({err})"));
        STARTED.store(false, Ordering::SeqCst);
    }
}

/// Retorna a notificação mais antiga ainda pendente na fila.
#[allow(dead_code)]
pub fn current() -> Option<Notification> {
    QUEUE.lock().ok()?.front().cloned()
}

/// Remove da fila a notificação com o `id` informado.
#[allow(dead_code)]
pub fn dismiss(id: u64) {
    if let Ok(mut queue) = QUEUE.lock() {
        queue.retain(|notif| notif.id != id);
    }
}

/// Indica se o modo Não Perturbe (Focus Assist) está ativo no Windows.
#[allow(dead_code)]
pub fn dnd_enabled() -> Option<bool> {
    #[cfg(windows)]
    {
        win::dnd_enabled()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Abre a página de notificações nas Configurações do Windows.
#[allow(dead_code)]
pub fn open_dnd_settings() {
    #[cfg(windows)]
    win::open_dnd_settings();
}

/// Tenta abrir o aplicativo dono da notificação via `shell:AppsFolder\<aumid>`.
#[allow(dead_code)]
pub fn open_app(notif: &Notification) {
    #[cfg(windows)]
    win::open_app(notif);
    #[cfg(not(windows))]
    let _ = notif;
}

fn enqueue(notif: Notification) {
    let Ok(mut queue) = QUEUE.lock() else { return };
    if queue.iter().any(|existing| existing.id == notif.id) {
        return;
    }
    while queue.len() >= MAX_QUEUE {
        queue.pop_front();
    }
    queue.push_back(notif);
}

/// Extrai `(title, body)` dos elementos `<text>...</text>` do XML de um toast.
/// Retorna `None` se não houver nenhum texto não vazio.
fn parse_toast_xml(xml: &str) -> Option<(String, String)> {
    let mut texts = Vec::new();
    let bytes = xml.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let Some(rel_start) = xml[i..].find("<text") else { break };
        let tag_start = i + rel_start;
        let after_name = tag_start + 5;

        // Garante que a tag é exatamente `<text>` ou `<text ...>`, e não `<textbox>`.
        let next_byte = bytes.get(after_name).copied();
        if !matches!(next_byte, Some(b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/')) {
            i = after_name;
            continue;
        }

        let Some(rel_gt) = xml[after_name..].find('>') else { break };
        let open_end = after_name + rel_gt;

        // Tag auto-fechada (`<text .../>`): sem conteúdo.
        if xml[after_name..open_end].trim_end().ends_with('/') {
            i = open_end + 1;
            continue;
        }

        let content_start = open_end + 1;
        let Some(rel_close) = xml[content_start..].find("</text>") else { break };
        let content_end = content_start + rel_close;

        let decoded = unescape_xml(&xml[content_start..content_end]);
        let trimmed = decoded.trim();
        if !trimmed.is_empty() {
            texts.push(trimmed.to_string());
        }

        i = content_end + "</text>".len();
    }

    if texts.is_empty() {
        return None;
    }
    let title = texts.remove(0);
    let body = texts.join(" ");
    Some((title, body))
}

/// Desescapa entidades XML básicas e numéricas em passagem única.
fn unescape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let Some(semi) = after.find(';') else {
            out.push('&');
            rest = after;
            continue;
        };
        let entity = &after[..semi];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            num if num.starts_with("#x") || num.starts_with("#X") => {
                u32::from_str_radix(&num[2..], 16).ok().and_then(char::from_u32)
            }
            num if num.starts_with('#') => num[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        if let Some(ch) = decoded {
            out.push(ch);
            rest = &after[semi + 1..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Converte o `PrimaryId` (AUMID) do banco do Windows em um nome amigável.
fn normalize_app_name(primary_id: &str) -> String {
    let raw = primary_id.trim();
    if raw.is_empty() {
        return "Windows".into();
    }
    let lower = raw.to_ascii_lowercase();

    if lower.contains("whatsapp") {
        return "WhatsApp".into();
    }
    if lower.contains("discord") {
        return "Discord".into();
    }
    if lower.contains("telegram") {
        return "Telegram".into();
    }
    if lower.contains("teams") {
        return "Teams".into();
    }
    if lower.contains("chrome") {
        return "Chrome".into();
    }
    if lower.contains("msedge") || lower.contains("microsoftedge") {
        return "Edge".into();
    }
    if lower.contains("outlook") || lower.contains("windowscommunicationsapps") || lower.contains("mail") {
        return "E-mail".into();
    }
    if lower.contains("explorer") || lower.starts_with("windows.systemtoast") || lower.starts_with("microsoft.windows")
    {
        return "Windows".into();
    }

    // Fallback limpo: remove `!App`, `_hash` de pacote UWP, caminho de `.exe` e prefixos.
    let without_bang = raw.split('!').next().unwrap_or(raw);
    let base = without_bang.rsplit(['\\', '/']).next().unwrap_or(without_bang);
    let base = base.strip_suffix(".exe").or_else(|| base.strip_suffix(".EXE")).unwrap_or(base);
    let without_hash = base.split('_').next().unwrap_or(base);
    let candidate = without_hash.rsplit('.').find(|part| !part.is_empty()).unwrap_or(without_hash).trim();

    if candidate.is_empty() {
        "Windows".into()
    } else {
        candidate.to_string()
    }
}

#[cfg(windows)]
mod win {
    use super::{enqueue, normalize_app_name, parse_toast_xml, Notification};
    use std::ffi::{c_char, c_int, c_void, CStr, CString};
    use std::fs::{self, File};
    use std::io::Read;
    use std::path::{Path, PathBuf};
    use std::ptr;
    use std::time::{Duration, SystemTime};
    use windows::core::{s, w, HSTRING, PCSTR, PCWSTR};
    use windows::Win32::Foundation::{FreeLibrary, HMODULE};
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    const SQLITE_OK: c_int = 0;
    const SQLITE_ROW: c_int = 100;
    const SQLITE_OPEN_READONLY: c_int = 1;
    const SQLITE_BUSY_TIMEOUT_MS: c_int = 200;
    const POLL_EVERY: Duration = Duration::from_millis(600);
    const DEBOUNCE: Duration = Duration::from_millis(80);

    #[derive(PartialEq, Eq)]
    enum DbStamp {
        Shm([u8; 32]),
        Files(u64, Option<SystemTime>, u64, Option<SystemTime>),
    }

    type FarProc = unsafe extern "system" fn() -> isize;
    type SqliteOpenV2 = unsafe extern "C" fn(*const c_char, *mut *mut c_void, c_int, *const c_char) -> c_int;
    type SqliteBusyTimeout = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
    type SqlitePrepareV2 =
        unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut *mut c_void, *mut *const c_char) -> c_int;
    type SqliteBindInt64 = unsafe extern "C" fn(*mut c_void, c_int, i64) -> c_int;
    type SqliteStep = unsafe extern "C" fn(*mut c_void) -> c_int;
    type SqliteColumnInt64 = unsafe extern "C" fn(*mut c_void, c_int) -> i64;
    type SqliteColumnText = unsafe extern "C" fn(*mut c_void, c_int) -> *const u8;
    type SqliteFinalize = unsafe extern "C" fn(*mut c_void) -> c_int;
    type SqliteClose = unsafe extern "C" fn(*mut c_void) -> c_int;

    struct SqliteApi {
        module: HMODULE,
        open_v2: SqliteOpenV2,
        busy_timeout: SqliteBusyTimeout,
        prepare_v2: SqlitePrepareV2,
        bind_int64: SqliteBindInt64,
        step: SqliteStep,
        column_int64: SqliteColumnInt64,
        column_text: SqliteColumnText,
        finalize: SqliteFinalize,
        close: SqliteClose,
    }

    impl SqliteApi {
        fn load() -> Option<Self> {
            unsafe {
                let module = LoadLibraryW(w!("winsqlite3.dll")).ok()?;
                let get = |name: PCSTR| GetProcAddress(module, name);
                let Some(open_v2) = get(s!("sqlite3_open_v2")) else {
                    let _ = FreeLibrary(module);
                    return None;
                };
                let Some(busy_timeout) = get(s!("sqlite3_busy_timeout")) else {
                    let _ = FreeLibrary(module);
                    return None;
                };
                let Some(prepare_v2) = get(s!("sqlite3_prepare_v2")) else {
                    let _ = FreeLibrary(module);
                    return None;
                };
                let Some(bind_int64) = get(s!("sqlite3_bind_int64")) else {
                    let _ = FreeLibrary(module);
                    return None;
                };
                let Some(step) = get(s!("sqlite3_step")) else {
                    let _ = FreeLibrary(module);
                    return None;
                };
                let Some(column_int64) = get(s!("sqlite3_column_int64")) else {
                    let _ = FreeLibrary(module);
                    return None;
                };
                let Some(column_text) = get(s!("sqlite3_column_text")) else {
                    let _ = FreeLibrary(module);
                    return None;
                };
                let Some(finalize) = get(s!("sqlite3_finalize")) else {
                    let _ = FreeLibrary(module);
                    return None;
                };
                let Some(close) = get(s!("sqlite3_close")) else {
                    let _ = FreeLibrary(module);
                    return None;
                };

                Some(Self {
                    module,
                    open_v2: std::mem::transmute::<FarProc, SqliteOpenV2>(open_v2),
                    busy_timeout: std::mem::transmute::<FarProc, SqliteBusyTimeout>(busy_timeout),
                    prepare_v2: std::mem::transmute::<FarProc, SqlitePrepareV2>(prepare_v2),
                    bind_int64: std::mem::transmute::<FarProc, SqliteBindInt64>(bind_int64),
                    step: std::mem::transmute::<FarProc, SqliteStep>(step),
                    column_int64: std::mem::transmute::<FarProc, SqliteColumnInt64>(column_int64),
                    column_text: std::mem::transmute::<FarProc, SqliteColumnText>(column_text),
                    finalize: std::mem::transmute::<FarProc, SqliteFinalize>(finalize),
                    close: std::mem::transmute::<FarProc, SqliteClose>(close),
                })
            }
        }

        fn open_readonly(&self, path: &Path) -> Option<*mut c_void> {
            let path_str = path.to_str()?;
            let c_path = CString::new(path_str).ok()?;
            let mut db: *mut c_void = ptr::null_mut();
            let rc = unsafe { (self.open_v2)(c_path.as_ptr(), &mut db, SQLITE_OPEN_READONLY, ptr::null()) };
            if rc != SQLITE_OK || db.is_null() {
                if !db.is_null() {
                    unsafe { (self.close)(db) };
                }
                return None;
            }
            unsafe { (self.busy_timeout)(db, SQLITE_BUSY_TIMEOUT_MS) };
            Some(db)
        }

        fn max_toast_id(&self, db_path: &Path) -> Option<i64> {
            let db = self.open_readonly(db_path)?;
            let sql = c"SELECT COALESCE(MAX(Id), 0) FROM Notification WHERE Type = 'toast'";
            let mut stmt: *mut c_void = ptr::null_mut();
            let mut max_id = None;

            unsafe {
                if (self.prepare_v2)(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) == SQLITE_OK && !stmt.is_null() {
                    if (self.step)(stmt) == SQLITE_ROW {
                        max_id = Some((self.column_int64)(stmt, 0));
                    }
                    (self.finalize)(stmt);
                }
                (self.close)(db);
            }
            max_id
        }

        fn fetch_since(&self, db_path: &Path, last_id: i64) -> Vec<Notification> {
            let Some(db) = self.open_readonly(db_path) else {
                return Vec::new();
            };
            let sql = c"SELECT n.Id, COALESCE(h.PrimaryId, ''), n.Payload \
                         FROM Notification n \
                         LEFT JOIN NotificationHandler h ON n.HandlerId = h.RecordId \
                         WHERE n.Type = 'toast' AND n.Id > ?1 \
                         ORDER BY n.Id ASC LIMIT 10";
            let mut stmt: *mut c_void = ptr::null_mut();
            let mut out = Vec::new();

            unsafe {
                if (self.prepare_v2)(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) == SQLITE_OK && !stmt.is_null() {
                    if (self.bind_int64)(stmt, 1, last_id) == SQLITE_OK {
                        while (self.step)(stmt) == SQLITE_ROW {
                            let id = (self.column_int64)(stmt, 0);
                            if id <= 0 {
                                continue;
                            }
                            let aumid = self.read_text(stmt, 1);
                            let payload = self.read_text(stmt, 2);
                            let Some((title, body)) = parse_toast_xml(&payload) else {
                                continue;
                            };
                            out.push(Notification {
                                id: id as u64,
                                app: normalize_app_name(&aumid),
                                aumid,
                                title,
                                body,
                                url: None,
                            });
                        }
                    }
                    (self.finalize)(stmt);
                }
                (self.close)(db);
            }
            out
        }

        unsafe fn read_text(&self, stmt: *mut c_void, col: c_int) -> String {
            let ptr = (self.column_text)(stmt, col);
            if ptr.is_null() {
                return String::new();
            }
            CStr::from_ptr(ptr as *const c_char).to_string_lossy().into_owned()
        }
    }

    impl Drop for SqliteApi {
        fn drop(&mut self) {
            unsafe {
                let _ = FreeLibrary(self.module);
            }
        }
    }

    fn notifications_dir() -> Option<PathBuf> {
        let local = std::env::var_os("LOCALAPPDATA")?;
        Some(PathBuf::from(local).join("Microsoft\\Windows\\Notifications"))
    }

    /// Assinatura leve do estado do banco: lê apenas os 32 bytes de `-shm`
    /// quando ele existe; recorre aos metadados de `-wal` e `.db` caso contrário.
    fn db_stamp(shm_path: &Path, wal_path: &Path, db_path: &Path) -> DbStamp {
        if let Ok(mut file) = File::open(shm_path) {
            let mut shm = [0u8; 32];
            if file.read(&mut shm).is_ok_and(|n| n > 0) {
                return DbStamp::Shm(shm);
            }
        }
        let meta = |path: &Path| fs::metadata(path).map(|m| (m.len(), m.modified().ok())).unwrap_or((0, None));
        let (wal_len, wal_mod) = meta(wal_path);
        let (db_len, db_mod) = meta(db_path);
        DbStamp::Files(wal_len, wal_mod, db_len, db_mod)
    }

    pub fn watch_loop(wake: impl Fn() + Send + 'static) {
        let Some(sqlite) = SqliteApi::load() else {
            crate::perf::line("notifications: failed to load winsqlite3.dll".to_string());
            return;
        };
        let Some(dir) = notifications_dir() else {
            crate::perf::line("notifications: LOCALAPPDATA not set".to_string());
            return;
        };
        let shm_path = dir.join("wpndatabase.db-shm");
        let wal_path = dir.join("wpndatabase.db-wal");
        let db_path = dir.join("wpndatabase.db");

        // Ignora notificações antigas já presentes no banco antes de iniciar.
        let mut last_id = sqlite.max_toast_id(&db_path).unwrap_or(0);
        let mut last_stamp = db_stamp(&shm_path, &wal_path, &db_path);
        crate::perf::line(format!("notifications: watching wpndatabase.db (last_id={last_id})"));

        loop {
            std::thread::sleep(POLL_EVERY);
            let stamp = db_stamp(&shm_path, &wal_path, &db_path);
            if stamp == last_stamp {
                continue;
            }

            // Aguarda o WpnUserService concluir a transação no WAL.
            std::thread::sleep(DEBOUNCE);
            last_stamp = db_stamp(&shm_path, &wal_path, &db_path);

            let mut arrived = sqlite.fetch_since(&db_path, last_id);
            if arrived.is_empty() {
                if let Some(latest) = sqlite.max_toast_id(&db_path) {
                    if latest > 0 && latest < last_id {
                        // O Windows recriou o banco: reinicia o cursor e busca novamente.
                        last_id = 0;
                        arrived = sqlite.fetch_since(&db_path, last_id);
                        if arrived.is_empty() {
                            last_id = latest;
                        }
                    } else if latest > last_id {
                        last_id = latest;
                    }
                }
            }
            if arrived.is_empty() {
                continue;
            }
            for notif in arrived {
                if notif.id as i64 > last_id {
                    last_id = notif.id as i64;
                }
                crate::perf::line(format!("notifications: #{} {}", notif.id, notif.app));
                enqueue(notif);
            }
            wake();
        }
    }

    /// Consulta `WNF_SHEL_QUIETHOURS_ACTIVE_PROFILE_CHANGED` via `ntdll.dll`.
    pub fn dnd_enabled() -> Option<bool> {
        // WNF_SHEL_QUIETHOURS_ACTIVE_PROFILE_CHANGED = 0x0d83063ea3bf1c75
        // Em little-endian, WNF_STATE_NAME.Data[0] = low u32, Data[1] = high u32.
        const STATE_NAME: [u32; 2] = [0xa3bf_1c75, 0x0d83_063e];

        type NtQueryWnfStateData = unsafe extern "system" fn(
            state_name: *const [u32; 2],
            type_id: *const c_void,
            explicit_scope: *const c_void,
            change_stamp: *mut u32,
            buffer: *mut c_void,
            buffer_size: *mut u32,
        ) -> i32;

        unsafe {
            let module = GetModuleHandleW(w!("ntdll.dll")).ok()?;
            let func = GetProcAddress(module, s!("NtQueryWnfStateData"))?;
            let query = std::mem::transmute::<FarProc, NtQueryWnfStateData>(func);
            let mut stamp = 0u32;
            let mut profile = 0u32;
            let mut size = std::mem::size_of::<u32>() as u32;
            let status = query(
                &STATE_NAME,
                ptr::null(),
                ptr::null(),
                &mut stamp,
                &mut profile as *mut u32 as *mut c_void,
                &mut size,
            );
            (status == 0 && size >= std::mem::size_of::<u32>() as u32).then_some(profile > 0)
        }
    }

    pub fn open_dnd_settings() {
        unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                w!("ms-settings:notifications"),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
        }
    }

    pub fn open_app(notif: &Notification) {
        if let Some(url) = notif.url.as_deref().map(str::trim) {
            if url.starts_with("https://") && !url.chars().any(|c| matches!(c, '"' | '\r' | '\n' | '\0')) {
                let target = HSTRING::from(url);
                unsafe {
                    ShellExecuteW(None, w!("open"), &target, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
                }
                return;
            }
        }
        let aumid = notif.aumid.trim();
        if aumid.is_empty() || aumid.chars().any(|c| matches!(c, '"' | '\r' | '\n' | '\0')) {
            return;
        }
        let target = HSTRING::from(format!("shell:AppsFolder\\{aumid}"));
        unsafe {
            ShellExecuteW(None, w!("open"), &target, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_um_texto() {
        let xml = "<toast><visual><binding><text>Atualização concluída</text></binding></visual></toast>";
        assert_eq!(parse_toast_xml(xml), Some(("Atualização concluída".into(), String::new())));
    }

    #[test]
    fn xml_dois_textos() {
        let xml = concat!(
            r#"<toast><visual><binding template="ToastGeneric">"#,
            r#"<text id="1">Lucas</text><text id="2">Bora jogar?</text>"#,
            r#"</binding></visual></toast>"#,
        );
        assert_eq!(parse_toast_xml(xml), Some(("Lucas".into(), "Bora jogar?".into())));
    }

    #[test]
    fn xml_tres_textos() {
        let xml = concat!(
            "<toast><visual><binding>",
            "<text>Grupo</text><text>Ana:</text><text>Cheguei!</text>",
            "</binding></visual></toast>",
        );
        assert_eq!(parse_toast_xml(xml), Some(("Grupo".into(), "Ana: Cheguei!".into())));
    }

    #[test]
    fn xml_entidades() {
        let xml = concat!(
            "<toast><text>A &amp; B &lt;3&gt;</text>",
            "<text>&quot;Oi&quot; &apos;mundo&#39; &#x21; &amp;lt;</text></toast>",
        );
        assert_eq!(parse_toast_xml(xml), Some(("A & B <3>".into(), "\"Oi\" 'mundo' ! &lt;".into())));
    }

    #[test]
    fn xml_vazio_ou_sem_text() {
        assert_eq!(parse_toast_xml(""), None);
        assert_eq!(parse_toast_xml("<toast><visual></visual></toast>"), None);
        assert_eq!(parse_toast_xml("<toast><text>   </text><text/></toast>"), None);
        assert_eq!(parse_toast_xml("<toast><textbox>Ignorar</textbox></toast>"), None);
    }

    #[test]
    fn normalizacao_nomes_de_app() {
        assert_eq!(normalize_app_name("5319275A.WhatsAppDesktop_cv1g1gvanyjgm!App"), "WhatsApp");
        assert_eq!(normalize_app_name("com.squirrel.Discord.Discord"), "Discord");
        assert_eq!(normalize_app_name("Telegram.TelegramDesktop_1234!App"), "Telegram");
        assert_eq!(normalize_app_name("MSTeams_8wekyb3d8bbwe!MSTeams"), "Teams");
        assert_eq!(normalize_app_name("Chrome._crx_abcdef"), "Chrome");
        assert_eq!(normalize_app_name("MSEdge"), "Edge");
        assert_eq!(normalize_app_name("Microsoft.OutlookForWindows_8wekyb3d8bbwe!App"), "E-mail");
        assert_eq!(normalize_app_name("microsoft.windowscommunicationsapps_8wekyb3d8bbwe!App"), "E-mail");
        assert_eq!(normalize_app_name("Windows.SystemToast.SecurityAndMaintenance"), "Windows");
        assert_eq!(normalize_app_name("Microsoft.Windows.Explorer"), "Windows");
        assert_eq!(normalize_app_name(""), "Windows");
        assert_eq!(normalize_app_name("C:\\Program Files\\Spotify\\Spotify.exe"), "Spotify");
        assert_eq!(normalize_app_name("Vendor.MeuApp_abcd1234!App"), "MeuApp");
    }
}
