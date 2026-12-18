//! Pedidos do iFood: notificações no notch a partir da extensão do navegador.
//!
//! Uma extensão do navegador (pasta `extension/`) lê o andamento do pedido
//! numa aba do iFood (qualquer página do site, logado) ou em segundo plano e
//! manda para a ilha por `http://127.0.0.1:47615/ifood`. A ilha só escuta no
//! próprio PC (nada vem da internet) e só aceita o que vem de uma extensão do
//! navegador.
//!
//! O que chega é um texto curto, uma informação por linha:
//! `order=<id>`, `stage=shipping`, `store=Lanchonete`, `number=4242`,
//! `eta=20:10-20:25`, `code=1234`, `chat=2`, `driver=João S.`, `vehicle=moto`.
//! Quando o pedido sai de vista, chega `gone=<id>`. Se o login do iFood
//! acabou (precisa entrar de novo), chega `login=expired` e depois `login=ok`.
//!
//! A extensão repete o estado periodicamente (heartbeat), mas este módulo só
//! dispara `notifications::push_external` quando há novidade real (novo
//! pedido, avanço de etapa, código de entrega, nova mensagem ou login expirado).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Mutex;
use std::time::Duration;

pub const PORT: u16 = 47615;
/// Tamanho máximo do que a extensão manda.
const MAX_BODY: usize = 4096;

/// Etapa do pedido, na ordem em que acontecem.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    Unknown,
    Placed,
    Confirmed,
    Preparing,
    Driver,
    Ready,
    Pickup,
    Collected,
    Shipping,
    Arrived,
    Delivered,
    Cancelled,
}

impl Stage {
    fn parse(key: &str) -> Stage {
        match key {
            "placed" => Stage::Placed,
            "confirmed" => Stage::Confirmed,
            "preparing" => Stage::Preparing,
            "driver" => Stage::Driver,
            "ready" => Stage::Ready,
            "pickup" => Stage::Pickup,
            "collected" => Stage::Collected,
            "shipping" => Stage::Shipping,
            "arrived" => Stage::Arrived,
            "delivered" => Stage::Delivered,
            "cancelled" => Stage::Cancelled,
            _ => Stage::Unknown,
        }
    }

    fn text(self) -> &'static str {
        match self {
            Stage::Unknown => "Acompanhando pedido",
            Stage::Placed => "Pedido enviado",
            Stage::Confirmed => "Pedido confirmado",
            Stage::Preparing => "Em preparo",
            Stage::Driver => "Entregador indo à loja",
            Stage::Ready => "Pronto na loja",
            Stage::Pickup => "Entregador na loja",
            Stage::Collected => "Entregador pegou",
            Stage::Shipping => "A caminho",
            Stage::Arrived => "Entregador chegou!",
            Stage::Delivered => "Entregue",
            Stage::Cancelled => "Cancelado",
        }
    }

    fn is_final(self) -> bool {
        matches!(self, Stage::Delivered | Stage::Cancelled)
    }
}

#[derive(Clone, Debug)]
struct Order {
    id: String,
    stage: Stage,
    store: String,
    eta: String,
    code: String,
    chats: u32,
    number: String,
    driver: String,
    vehicle: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Notif {
    title: String,
    body: String,
    url: String,
}

#[derive(Default)]
struct Orders {
    list: Vec<Order>,
    login_warned: bool,
}

impl Orders {
    /// Aplica o que a extensão mandou e devolve apenas as notificações inéditas.
    fn apply(&mut self, text: &str) -> Vec<Notif> {
        let mut fields = std::collections::HashMap::new();
        for line in text.lines() {
            if let Some((key, value)) = line.split_once('=') {
                fields.insert(key.trim(), clean(value));
            }
        }
        if let Some(state) = fields.get("login") {
            if state != "expired" {
                self.login_warned = false;
                return Vec::new();
            }
            if self.login_warned {
                return Vec::new();
            }
            self.login_warned = true;
            crate::perf::line("ifood: login expired".to_string());
            return vec![Notif {
                title: "Entre no iFood de novo".to_string(),
                body: "Sessão expirada — abra o iFood para continuar acompanhando".to_string(),
                url: "https://www.ifood.com.br/".to_string(),
            }];
        }
        if let Some(id) = fields.get("gone") {
            self.list.retain(|o| &o.id != id);
            return Vec::new();
        }
        let Some(id) = fields.get("order").filter(|id| !id.is_empty() && id.as_str() != "login") else {
            return Vec::new();
        };
        let stage = Stage::parse(fields.get("stage").map_or("", String::as_str));
        let store = fields.get("store").cloned().unwrap_or_default();
        let eta: String = fields
            .get("eta")
            .map(|eta| eta.chars().filter(|c| c.is_ascii_digit() || *c == ':' || *c == '-').take(11).collect())
            .unwrap_or_default();
        let code: String = fields
            .get("code")
            .map(|code| code.chars().filter(char::is_ascii_digit).take(6).collect())
            .unwrap_or_default();
        let chats = fields.get("chat").and_then(|n| n.parse().ok()).unwrap_or(0u32).min(999);
        let text_field = |key: &str, max: usize| -> String {
            fields.get(key).map(|v| v.chars().take(max).collect()).unwrap_or_default()
        };
        let number: String = text_field("number", 12).chars().filter(char::is_ascii_digit).collect();
        let (driver, vehicle) = (text_field("driver", 30), text_field("vehicle", 10));

        let Some(order) = self.list.iter_mut().find(|o| &o.id == id) else {
            // Pedido antigo (já entregue quando a aba abriu): não interessa.
            if stage.is_final() {
                return Vec::new();
            }
            crate::perf::line(format!("ifood: order {} {stage:?} eta={eta} chats={chats}", short(id)));
            let order = Order { id: id.clone(), stage, store, eta, code, chats, number, driver, vehicle };
            let notif =
                Notif { title: order.stage.text().to_string(), body: order_body(&order), url: order_url(&order.id) };
            if self.list.len() >= 20 {
                if let Some(pos) = self.list.iter().position(|o| o.stage.is_final()) {
                    self.list.remove(pos);
                } else {
                    self.list.remove(0);
                }
            }
            self.list.push(order);
            return vec![notif];
        };

        // A etapa só avança (uma aba atrasada não faz o pedido "voltar").
        let advanced = stage > order.stage;
        let new_code = !code.is_empty() && code != order.code;
        let new_chat = chats > order.chats;

        if advanced {
            order.stage = stage;
        }
        if new_code {
            order.code = code;
        }
        order.chats = order.chats.max(chats);
        for (field, value) in [
            (&mut order.store, store),
            (&mut order.eta, eta),
            (&mut order.number, number),
            (&mut order.driver, driver),
            (&mut order.vehicle, vehicle),
        ] {
            if !value.is_empty() && *field != value {
                *field = value;
            }
        }

        let mut notifs = Vec::new();
        if advanced {
            notifs.push(Notif {
                title: order.stage.text().to_string(),
                body: order_body(order),
                url: order_url(&order.id),
            });
        }
        if new_code && !advanced {
            notifs.push(Notif {
                title: format!("Código de entrega: {}", order.code),
                body: order_label(order),
                url: order_url(&order.id),
            });
        }
        if new_chat {
            notifs.push(Notif {
                title: "Nova mensagem no iFood".to_string(),
                body: order_label(order),
                url: order_url(&order.id),
            });
        }
        if !notifs.is_empty() {
            crate::perf::line(format!(
                "ifood: order {} {:?} code={} chats={chats}",
                short(id),
                order.stage,
                if order.code.is_empty() { "-" } else { "yes" }
            ));
        }
        notifs
    }
}

static ORDERS: Mutex<Orders> = Mutex::new(Orders { list: Vec::new(), login_warned: false });

fn order_url(id: &str) -> String {
    if !id.is_empty() && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        format!("https://www.ifood.com.br/pedido/{id}/acompanhar")
    } else {
        "https://www.ifood.com.br/".to_string()
    }
}

fn order_label(order: &Order) -> String {
    match (order.store.is_empty(), order.number.is_empty()) {
        (false, false) => format!("{} #{}", order.store, order.number),
        (false, true) => order.store.clone(),
        (true, false) => format!("Pedido #{}", order.number),
        (true, true) => "Pedido iFood".to_string(),
    }
}

fn order_body(order: &Order) -> String {
    let mut parts = vec![order_label(order)];
    if !order.stage.is_final() {
        if !order.eta.is_empty() {
            parts.push(format!("Prev. {}", order.eta));
        }
        if !order.code.is_empty() {
            parts.push(format!("Código {}", order.code));
        }
        if !order.driver.is_empty() {
            if order.vehicle.is_empty() {
                parts.push(order.driver.clone());
            } else {
                parts.push(format!("{} ({})", order.driver, order.vehicle));
            }
        }
    }
    parts.join(" · ")
}

/// Uma linha só, sem caracteres de controle, tamanho limitado.
fn clean(value: &str) -> String {
    value.chars().filter(|c| !c.is_control()).take(80).collect::<String>().trim().to_string()
}

fn short(id: &str) -> &str {
    &id[..id.len().min(8)]
}

/// Começa a escutar a extensão e encaminha novidades como notificações no notch.
pub fn start() {
    let spawned = std::thread::Builder::new().name("ifood".into()).stack_size(256 * 1024).spawn(move || {
        extension::refresh();
        // A porta pode estar com a ilha anterior por um instante (ex.: logo
        // depois de uma atualização): tenta de novo até ela sair.
        let mut warned = false;
        let listener = loop {
            match TcpListener::bind(("127.0.0.1", PORT)) {
                Ok(listener) => break listener,
                Err(err) => {
                    if !warned {
                        crate::perf::line(format!("ifood: port {PORT} busy ({err}), trying again"));
                        warned = true;
                    }
                    std::thread::sleep(Duration::from_secs(3));
                }
            }
        };
        crate::perf::line(format!("ifood: listening on 127.0.0.1:{PORT}"));
        for stream in listener.incoming().flatten() {
            if let Some(body) = receive(stream) {
                extension::heard();
                let notifs = ORDERS.lock().map(|mut orders| orders.apply(&body)).unwrap_or_default();
                for notif in notifs {
                    crate::notifications::push_external(
                        String::from("iFood"),
                        notif.title,
                        notif.body,
                        Some(notif.url),
                    );
                }
            }
        }
    });
    if let Err(err) = spawned {
        crate::perf::line(format!("ifood: could not start ({err})"));
    }
}

/// Lê um pedido HTTP bem simples. Devolve o texto se veio da extensão.
fn receive(stream: TcpStream) -> Option<String> {
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    let mut writer = stream.try_clone().ok()?;
    let mut reader = BufReader::new(stream.take(MAX_BODY as u64 + 8192));

    let mut first = String::new();
    reader.read_line(&mut first).ok()?;
    let mut parts = first.split_whitespace();
    let (method, path) = (parts.next()?.to_string(), parts.next()?.to_string());
    let (mut origin, mut length) = (String::new(), 0usize);
    for _ in 0..64 {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            match name.trim().to_ascii_lowercase().as_str() {
                "origin" => origin = value.trim().to_string(),
                "content-length" => length = value.trim().parse().unwrap_or(usize::MAX),
                _ => {}
            }
        }
    }

    // Só extensões do navegador. Um site qualquer também consegue mandar
    // para 127.0.0.1, mas o navegador põe o endereço do site em "Origin".
    let from_extension =
        ["chrome-extension://", "extension://", "moz-extension://"].iter().any(|scheme| origin.starts_with(scheme));
    let cors = if from_extension {
        format!(
            "Access-Control-Allow-Origin: {origin}\r\nAccess-Control-Allow-Methods: POST\r\n\
             Access-Control-Allow-Headers: Content-Type\r\nAccess-Control-Allow-Private-Network: true\r\n"
        )
    } else {
        String::new()
    };
    let accepted = from_extension && path == "/ifood";
    let status = match method.as_str() {
        "OPTIONS" if accepted => "204 No Content",
        "POST" if accepted && length <= MAX_BODY => "204 No Content",
        _ => "403 Forbidden",
    };
    let mut body = None;
    if status.starts_with("204") && method == "POST" {
        let mut buffer = vec![0u8; length];
        reader.read_exact(&mut buffer).ok()?;
        body = Some(String::from_utf8_lossy(&buffer).into_owned());
    }
    let _ = writer
        .write_all(format!("HTTP/1.1 {status}\r\n{cors}Content-Length: 0\r\nConnection: close\r\n\r\n").as_bytes());
    body
}

/// Os arquivos da extensão vão junto dentro do .exe. A ilha os coloca numa
/// pasta do PC para você carregar no Chrome/Edge ("Carregar sem compactação").
pub mod extension {
    use std::path::PathBuf;

    const FILES: [(&str, &str); 7] = [
        ("manifest.json", include_str!("../extension/manifest.json")),
        ("reader.js", include_str!("../extension/reader.js")),
        ("page.js", include_str!("../extension/page.js")),
        ("bridge.js", include_str!("../extension/bridge.js")),
        ("background.js", include_str!("../extension/background.js")),
        ("popup.html", include_str!("../extension/popup.html")),
        ("popup.js", include_str!("../extension/popup.js")),
    ];

    /// `%LOCALAPPDATA%\Islandbar\extensao-ifood`.
    pub fn folder() -> Option<PathBuf> {
        if let Some(dir) = std::env::var_os("ISLANDBAR_DEBUG_EXTENSION_DIR") {
            return Some(dir.into());
        }
        let base = std::env::var_os("LOCALAPPDATA")?;
        Some(PathBuf::from(base).join("Islandbar").join("extensao-ifood"))
    }

    /// Escreve (ou atualiza) os arquivos na pasta. Só regrava o que mudou.
    pub fn write() -> Option<PathBuf> {
        let dir = folder()?;
        std::fs::create_dir_all(&dir).ok()?;
        for (name, content) in FILES {
            let path = dir.join(name);
            if std::fs::read_to_string(&path).ok().as_deref() != Some(content) {
                std::fs::write(&path, content).ok()?;
            }
        }
        Some(dir)
    }

    /// Ao abrir a ilha: se a extensão já foi instalada, deixa os arquivos na
    /// versão desta ilha (o navegador lê de novo quando reinicia).
    pub fn refresh() {
        if folder().is_some_and(|dir| dir.exists()) {
            write();
        }
    }

    /// Valor do registro com a última vez (segundos desde 1970) em que a
    /// extensão falou com a ilha.
    const STORE: &str = "Extension";
    /// Sem notícias da extensão por mais que isso, ela pode ter sido removida.
    const FORGET_AFTER: u64 = 30 * 24 * 3600;

    fn unix_now() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
    }

    /// A extensão mandou algo: anota no registro (no máximo uma vez por hora).
    pub(super) fn heard() {
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        static LAST: AtomicU64 = AtomicU64::new(0);
        let now = unix_now();
        if now.saturating_sub(LAST.load(Relaxed)) >= 3600 {
            LAST.store(now, Relaxed);
            crate::settings::store::write(STORE, &now.to_string());
        }
    }

    /// A extensão já está instalada em algum navegador? Vale se:
    /// - ela falou com a ilha nos últimos 30 dias, ou
    /// - as configurações do Chrome, Edge, Brave ou Opera têm a pasta dela
    ///   carregada ("Carregar sem compactação" guarda o caminho da pasta lá).
    ///
    /// Lê alguns arquivos pequenos: chamar só ao abrir o cartão inicial.
    pub fn installed() -> bool {
        let recent = crate::settings::store::read(STORE)
            .and_then(|text| text.trim().parse::<u64>().ok())
            .is_some_and(|at| unix_now().saturating_sub(at) < FORGET_AFTER);
        recent || loaded_in_a_browser()
    }

    fn loaded_in_a_browser() -> bool {
        let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        let roaming = std::env::var_os("APPDATA").map(PathBuf::from);
        let mut roots: Vec<PathBuf> = Vec::new();
        if let Some(local) = &local {
            for browser in ["Google/Chrome", "Microsoft/Edge", "BraveSoftware/Brave-Browser"] {
                roots.push(local.join(browser).join("User Data"));
            }
        }
        if let Some(roaming) = &roaming {
            roots.push(roaming.join("Opera Software"));
        }
        let Some(name) = folder().and_then(|dir| dir.file_name().map(|n| n.to_string_lossy().into_owned())) else {
            return false;
        };
        for root in roots {
            // Cada perfil do navegador é uma pasta ("Default", "Profile 1"...).
            let Ok(profiles) = std::fs::read_dir(&root) else { continue };
            for profile in profiles.flatten() {
                for file in ["Secure Preferences", "Preferences"] {
                    let path = profile.path().join(file);
                    let small = std::fs::metadata(&path).is_ok_and(|m| m.len() < 20 * 1024 * 1024);
                    if small && std::fs::read(&path).is_ok_and(|bytes| contains(&bytes, name.as_bytes())) {
                        crate::perf::line(format!("ifood: extension found in {}", path.display()));
                        return true;
                    }
                }
            }
        }
        false
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
    }

    /// Botão do cartão inicial: prepara a pasta e abre no Explorador.
    pub fn open() {
        let Some(dir) = write() else {
            crate::perf::line("ifood: could not write the extension folder".to_string());
            return;
        };
        crate::perf::line(format!("ifood: extension folder {}", dir.display()));
        #[cfg(windows)]
        {
            let _ = std::process::Command::new("explorer").arg(&dir).spawn();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(stage: &str, chats: u32) -> String {
        format!("order=abc123\nstage={stage}\nstore=Lanche Bom\neta=20:10-20:25\ncode=\nchat={chats}")
    }

    #[test]
    fn notifica_apenas_novidades() {
        let mut orders = Orders::default();
        let first = orders.apply(&text("preparing", 0));
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].title, "Em preparo");
        assert_eq!(first[0].body, "Lanche Bom · Prev. 20:10-20:25");
        assert_eq!(first[0].url, "https://www.ifood.com.br/pedido/abc123/acompanhar");

        // Heartbeat repetido: nenhuma notificação.
        assert!(orders.apply(&text("preparing", 0)).is_empty());

        // Avanço de etapa notifica; aba atrasada não volta etapa.
        let adv = orders.apply(&text("shipping", 0));
        assert_eq!(adv.len(), 1);
        assert_eq!(adv[0].title, "A caminho");
        assert!(orders.apply(&text("preparing", 0)).is_empty());

        // Código e nova mensagem notificam uma vez cada.
        let code_notif = orders.apply("order=abc123\nstage=shipping\ncode=4567");
        assert_eq!(code_notif.len(), 1);
        assert_eq!(code_notif[0].title, "Código de entrega: 4567");
        assert!(orders.apply("order=abc123\nstage=shipping\ncode=4567").is_empty());

        let chat_notif = orders.apply(&text("shipping", 1));
        assert_eq!(chat_notif.len(), 1);
        assert_eq!(chat_notif[0].title, "Nova mensagem no iFood");
        assert!(orders.apply(&text("shipping", 1)).is_empty());

        // Etapas finais notificam na primeira vez e depois silenciam.
        let done = orders.apply(&text("delivered", 1));
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].title, "Entregue");
        assert!(orders.apply(&text("delivered", 1)).is_empty());

        // Pedido que já chega entregue: ignorado.
        assert!(orders.apply(&text("delivered", 0).replace("abc123", "old")).is_empty());
    }

    #[test]
    fn aviso_de_login() {
        let mut orders = Orders::default();
        let warn = orders.apply("login=expired");
        assert_eq!(warn.len(), 1);
        assert_eq!(warn[0].title, "Entre no iFood de novo");
        assert_eq!(warn[0].url, "https://www.ifood.com.br/");
        // Heartbeat repetido não notifica de novo.
        assert!(orders.apply("login=expired").is_empty());
        // Ninguém finge ser o aviso.
        assert!(orders.apply("order=login\nstage=preparing").is_empty());
        // Login voltou e expirou de novo: volta a notificar.
        assert!(orders.apply("login=ok").is_empty());
        assert_eq!(orders.apply("login=expired").len(), 1);
    }

    #[test]
    fn limpa_o_que_chega() {
        let mut orders = Orders::default();
        let out = orders.apply("order=x\nstage=hacker\neta=20:10<b>\ncode=12ab34\nchat=-5");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].title, "Acompanhando pedido");
        assert_eq!(out[0].body, "Pedido iFood · Prev. 20:10 · Código 1234");
    }
}
