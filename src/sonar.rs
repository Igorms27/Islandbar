//! Integração com o SteelSeries GG Sonar (perfis de microfone + EQ).
//!
//! Mantém uma thread dedicada (`islandbar-sonar`) dormindo em um `mpsc::Receiver`
//! (0% de CPU em repouso). Só consulta a API local do Sonar quando o painel abre
//! (`refresh`) ou quando o usuário clica em um perfil (`select`).

use std::sync::{mpsc, Mutex, OnceLock};

/// Perfil de microfone + predefinição de EQ exposto para a interface.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MicProfile {
    pub key: &'static str,
    pub label: &'static str,
    pub preset_short: &'static str,
    pub active: bool,
}

/// Estado atual da integração com o SteelSeries GG Sonar.
#[allow(dead_code)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SonarState {
    pub available: bool,
    pub profiles: Vec<MicProfile>,
    pub switching: Option<&'static str>,
}

#[cfg_attr(not(windows), allow(dead_code))]
enum Cmd {
    Refresh,
    Select(&'static str),
}

static STATE: Mutex<SonarState> = Mutex::new(SonarState { available: false, profiles: Vec::new(), switching: None });
static TX: OnceLock<mpsc::Sender<Cmd>> = OnceLock::new();

/// Inicia a thread dedicada do Sonar. `wake` acorda a interface após mudanças.
#[allow(dead_code)]
pub fn start(wake: impl Fn() + Send + 'static) {
    #[cfg(windows)]
    win::start(wake);
    #[cfg(not(windows))]
    let _ = wake;
}

/// Pede uma releitura do estado atual do Sonar em segundo plano.
#[allow(dead_code)]
pub fn refresh() {
    if let Some(tx) = TX.get() {
        let _ = tx.send(Cmd::Refresh);
    }
}

/// Retorna uma cópia do último estado conhecido do Sonar.
#[allow(dead_code)]
pub fn state() -> SonarState {
    STATE.lock().map(|guard| guard.clone()).unwrap_or_default()
}

/// Solicita a troca do microfone e da predefinição de EQ para o perfil `key`.
#[allow(dead_code)]
pub fn select(key: &'static str) {
    if let Some(tx) = TX.get() {
        let _ = tx.send(Cmd::Select(key));
    }
}

// ---------------------------------------------------------------------------
// Definição dos perfis e parsing puro (compila e testa em qualquer SO)
// ---------------------------------------------------------------------------

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
struct ProfileSpec {
    key: &'static str,
    label: &'static str,
    preset_short: &'static str,
    device_needle: &'static str,
    config_needles: &'static [&'static str],
}

#[cfg_attr(not(windows), allow(dead_code))]
const PROFILES: [ProfileSpec; 2] = [
    ProfileSpec {
        key: "fifine",
        label: "Fifine",
        preset_short: "Alias Pro",
        device_needle: "fifine",
        config_needles: &["alias pro - boom arm", "alias pro"],
    },
    ProfileSpec {
        key: "fuxi",
        label: "Fuxi-H3",
        preset_short: "Broadcast High",
        device_needle: "fuxi",
        config_needles: &["broadcast high pitch", "broadcast"],
    },
];

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
struct ResolvedProfile {
    spec: &'static ProfileSpec,
    device_id: String,
    config_id: Option<String>,
}

/// Percent-encoding para segmentos de URL do Sonar (`{`, `}`, `.` e qualquer
/// byte fora de `[A-Za-z0-9-_~]` são codificados em `%XX`).
#[cfg_attr(not(windows), allow(dead_code))]
fn percent_encode(input: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(input.len() * 3);
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Converte a resposta de `/mode` no caminho correto de redirecionamentos.
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_mode(text: &str) -> &'static str {
    let mode = serde_json::from_str::<String>(text).unwrap_or_else(|_| text.trim().trim_matches('"').to_string());
    if mode.eq_ignore_ascii_case("stream") {
        "streamRedirections"
    } else {
        "classicRedirections"
    }
}

/// Procura em `/audioDevices` o primeiro dispositivo `capture` cujo nome contém `needle`.
#[cfg_attr(not(windows), allow(dead_code))]
fn find_capture_device(devices: &serde_json::Value, needle: &str) -> Option<String> {
    let needle = needle.to_lowercase();
    devices.as_array()?.iter().find_map(|item| {
        let flow = item["dataFlow"].as_str()?;
        if !flow.eq_ignore_ascii_case("capture") {
            return None;
        }
        let name = item["friendlyName"].as_str()?;
        if !name.to_lowercase().contains(&needle) {
            return None;
        }
        item["id"].as_str().filter(|id| !id.is_empty()).map(str::to_string)
    })
}

/// Procura em `/configs` uma predefinição `chatCapture` usando a ordem de fallback em `needles`.
#[cfg_attr(not(windows), allow(dead_code))]
fn find_chat_config(configs: &serde_json::Value, needles: &[&str]) -> Option<String> {
    let list = configs.as_array()?;
    for needle in needles {
        let needle = needle.to_lowercase();
        let found = list.iter().find_map(|item| {
            let device = item["virtualAudioDevice"].as_str()?;
            if !device.eq_ignore_ascii_case("chatCapture") {
                return None;
            }
            let name = item["name"].as_str()?;
            if !name.to_lowercase().contains(&needle) {
                return None;
            }
            item["id"].as_str().filter(|id| !id.is_empty()).map(str::to_string)
        });
        if found.is_some() {
            return found;
        }
    }
    None
}

/// Lê o `deviceId` atualmente selecionado para `mic` em `/(classic|stream)Redirections`.
#[cfg_attr(not(windows), allow(dead_code))]
fn current_mic_device(redirections: &serde_json::Value) -> Option<String> {
    redirections.as_array()?.iter().find_map(|item| {
        let id = item["id"].as_str()?;
        if !id.eq_ignore_ascii_case("mic") {
            return None;
        }
        item["deviceId"].as_str().filter(|id| !id.is_empty()).map(str::to_string)
    })
}

/// Lê o `id` da predefinição selecionada para `chatCapture` em `/configs/selected`.
#[cfg_attr(not(windows), allow(dead_code))]
fn selected_chat_config(selected: &serde_json::Value) -> Option<String> {
    selected.as_array()?.iter().find_map(|item| {
        let device = item["virtualAudioDevice"].as_str()?;
        if !device.eq_ignore_ascii_case("chatCapture") {
            return None;
        }
        item["id"].as_str().filter(|id| !id.is_empty()).map(str::to_string)
    })
}

/// Resolve os perfis conhecidos contra as listas de dispositivos e predefinições do Sonar.
#[cfg_attr(not(windows), allow(dead_code))]
fn resolve_profiles(devices: &serde_json::Value, configs: &serde_json::Value) -> Vec<ResolvedProfile> {
    PROFILES
        .iter()
        .filter_map(|spec| {
            let device_id = find_capture_device(devices, spec.device_needle)?;
            let config_id = find_chat_config(configs, spec.config_needles);
            Some(ResolvedProfile { spec, device_id, config_id })
        })
        .collect()
}

/// Monta o `SonarState` público a partir dos perfis resolvidos e da seleção atual.
#[cfg_attr(not(windows), allow(dead_code))]
fn build_state(resolved: &[ResolvedProfile], active_device: Option<&str>, active_config: Option<&str>) -> SonarState {
    if resolved.is_empty() {
        return SonarState::default();
    }
    let profiles = resolved
        .iter()
        .map(|profile| {
            let device_ok = active_device.is_some_and(|id| id.eq_ignore_ascii_case(&profile.device_id));
            let config_ok = match (&profile.config_id, active_config) {
                (Some(expected), Some(actual)) => actual.eq_ignore_ascii_case(expected),
                _ => true,
            };
            MicProfile {
                key: profile.spec.key,
                label: profile.spec.label,
                preset_short: profile.spec.preset_short,
                active: device_ok && config_ok,
            }
        })
        .collect();
    SonarState { available: true, profiles, switching: None }
}

// ---------------------------------------------------------------------------
// Cliente HTTP local e thread dedicada (somente Windows)
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod win {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

    static STARTED: AtomicBool = AtomicBool::new(false);

    pub(super) fn start(wake: impl Fn() + Send + 'static) {
        if STARTED.swap(true, Ordering::SeqCst) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        if TX.set(tx).is_err() {
            return;
        }
        let builder = std::thread::Builder::new().name("islandbar-sonar".into()).stack_size(256 * 1024);
        let spawned = builder.spawn(move || {
            let mut client: Option<Client> = None;
            // Fica 100% bloqueada aguardando comandos (0% CPU em repouso).
            while let Ok(cmd) = rx.recv() {
                let sonar = client.get_or_insert_with(Client::new);
                match cmd {
                    Cmd::Refresh => handle_refresh(sonar, &wake),
                    Cmd::Select(key) => handle_select(sonar, key, &wake),
                }
            }
        });
        if let Err(err) = spawned {
            crate::perf::line(format!("sonar: could not start ({err})"));
        }
    }

    fn handle_refresh(client: &mut Client, wake: &impl Fn()) {
        let next = client.query().unwrap_or_default();
        let changed = match STATE.lock() {
            Ok(mut guard) => {
                if *guard != next {
                    *guard = next;
                    true
                } else {
                    false
                }
            }
            Err(_) => false,
        };
        if changed {
            wake();
        }
    }

    fn handle_select(client: &mut Client, key: &'static str, wake: &impl Fn()) {
        if let Ok(mut guard) = STATE.lock() {
            guard.switching = Some(key);
        }
        wake();

        if let Err(err) = client.select_profile(key) {
            crate::perf::line(format!("sonar: select {key} failed ({err})"));
        } else {
            crate::perf::line(format!("sonar: select {key} ok"));
        }

        let next = client.query().unwrap_or_default();
        if let Ok(mut guard) = STATE.lock() {
            *guard = next;
        }
        wake();
    }

    struct Client {
        agent: ureq::Agent,
        web_addr: Option<String>,
    }

    impl Client {
        fn new() -> Self {
            use ureq::tls::{TlsConfig, TlsProvider};
            // O servidor local do SteelSeries GG usa certificado autoassinado em localhost.
            let agent = ureq::Agent::config_builder()
                .tls_config(TlsConfig::builder().provider(TlsProvider::NativeTls).disable_verification(true).build())
                .timeout_global(Some(Duration::from_secs(3)))
                .build()
                .new_agent();
            Self { agent, web_addr: None }
        }

        fn get_text(&self, url: &str) -> Result<String> {
            Ok(self.agent.get(url).call()?.body_mut().with_config().limit(2 * 1024 * 1024).read_to_string()?)
        }

        fn get_json(&self, url: &str) -> Result<serde_json::Value> {
            let text = self.get_text(url)?;
            Ok(serde_json::from_str(&text)?)
        }

        fn put_empty(&self, url: &str) -> Result<()> {
            let _ = self.agent.put(url).send_empty()?;
            Ok(())
        }

        /// Descobre o endereço HTTP atual do Sonar via `coreProps.json` e `/subApps`.
        fn discover_web_addr(&self) -> Option<String> {
            let base = std::env::var_os("PROGRAMDATA")?;
            let path = PathBuf::from(base).join("SteelSeries").join("SteelSeries Engine 3").join("coreProps.json");
            let text = std::fs::read_to_string(path).ok()?;
            let props: serde_json::Value = serde_json::from_str(&text).ok()?;
            let gg_addr = props["ggEncryptedAddress"].as_str()?.trim();
            if gg_addr.is_empty() {
                return None;
            }
            let sub_apps_url = if gg_addr.starts_with("http://") || gg_addr.starts_with("https://") {
                format!("{}/subApps", gg_addr.trim_end_matches('/'))
            } else {
                format!("https://{gg_addr}/subApps")
            };
            let sub_apps = self.get_json(&sub_apps_url).ok();
            // Devolve a memória das DLLs de TLS carregadas só para essa descoberta.
            crate::platform::trim_memory();
            let sub_apps = sub_apps?;
            let sonar = &sub_apps["subApps"]["sonar"];
            if sonar["isRunning"].as_bool() == Some(false) {
                return None;
            }
            let web = sonar["metadata"]["webServerAddress"].as_str()?.trim().trim_end_matches('/');
            (!web.is_empty()).then(|| web.to_string())
        }

        fn ensure_web_addr(&mut self) -> Option<String> {
            if let Some(addr) = &self.web_addr {
                return Some(addr.clone());
            }
            let addr = self.discover_web_addr()?;
            self.web_addr = Some(addr.clone());
            Some(addr)
        }

        fn query(&mut self) -> Option<SonarState> {
            if let Ok(state) = self.query_once() {
                return Some(state);
            }
            // Se o SteelSeries GG reiniciou em outra porta, redescobre uma vez.
            self.web_addr = None;
            self.query_once().ok()
        }

        fn query_once(&mut self) -> Result<SonarState> {
            let web = self.ensure_web_addr().ok_or("sonar indisponível")?;
            let mode_text = self.get_text(&format!("{web}/mode"))?;
            let redir_path = parse_mode(&mode_text);
            let devices = self.get_json(&format!("{web}/audioDevices"))?;
            let redirections = self.get_json(&format!("{web}/{redir_path}"))?;
            let configs = self.get_json(&format!("{web}/configs"))?;
            let selected = self.get_json(&format!("{web}/configs/selected")).ok();
            let resolved = resolve_profiles(&devices, &configs);
            let active_device = current_mic_device(&redirections);
            let active_config = selected.as_ref().and_then(selected_chat_config);
            Ok(build_state(&resolved, active_device.as_deref(), active_config.as_deref()))
        }

        fn select_profile(&mut self, key: &'static str) -> Result<()> {
            if self.select_once(key).is_ok() {
                return Ok(());
            }
            self.web_addr = None;
            self.select_once(key)
        }

        fn select_once(&mut self, key: &'static str) -> Result<()> {
            let web = self.ensure_web_addr().ok_or("sonar indisponível")?;
            let mode_text = self.get_text(&format!("{web}/mode"))?;
            let redir_path = parse_mode(&mode_text);
            let devices = self.get_json(&format!("{web}/audioDevices"))?;
            let configs = self.get_json(&format!("{web}/configs"))?;
            let resolved = resolve_profiles(&devices, &configs);
            let profile = resolved.into_iter().find(|item| item.spec.key == key).ok_or("perfil não encontrado")?;

            let encoded_device = percent_encode(&profile.device_id);
            self.put_empty(&format!("{web}/{redir_path}/mic/deviceId/{encoded_device}"))?;
            if let Some(config_id) = &profile.config_id {
                let encoded_config = percent_encode(config_id);
                self.put_empty(&format!("{web}/configs/{encoded_config}/select"))?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn percent_encode_device_id() {
        let id = "{0.0.1.00000000}.{a1b2-c3d4_e5~f6}";
        assert_eq!(percent_encode(id), "%7B0%2E0%2E1%2E00000000%7D%2E%7Ba1b2-c3d4_e5~f6%7D");
    }

    #[test]
    fn percent_encode_preserves_uuid_and_encodes_spaces() {
        assert_eq!(percent_encode("1234abcd-5678-90ef"), "1234abcd-5678-90ef");
        assert_eq!(percent_encode("mic a/b"), "mic%20a%2Fb");
    }

    #[test]
    fn parse_mode_classic_and_stream() {
        assert_eq!(parse_mode("\"classic\""), "classicRedirections");
        assert_eq!(parse_mode("classic"), "classicRedirections");
        assert_eq!(parse_mode("\"stream\""), "streamRedirections");
        assert_eq!(parse_mode("stream\n"), "streamRedirections");
    }

    #[test]
    fn match_devices_configs_and_active_state() {
        let devices = json!([
            { "id": "{0.0.0.0}.{out-1}", "friendlyName": "Fifine Speaker", "dataFlow": "render" },
            { "id": "{0.0.1.0}.{mic-fifine}", "friendlyName": "Microfone (Fifine Microphone)", "dataFlow": "capture" },
            { "id": "{0.0.1.0}.{mic-fuxi}", "friendlyName": "Headset (Havit Fuxi-H3)", "dataFlow": "capture" }
        ]);
        let configs = json!([
            { "id": "cfg-game", "name": "Alias Pro - Boom Arm", "virtualAudioDevice": "game" },
            { "id": "cfg-alias-generic", "name": "Alias Pro", "virtualAudioDevice": "chatCapture" },
            { "id": "cfg-alias-boom", "name": "Alias Pro - Boom Arm", "virtualAudioDevice": "chatCapture" },
            { "id": "cfg-broadcast", "name": "Broadcast", "virtualAudioDevice": "chatCapture" }
        ]);
        let redirections = json!([
            { "id": "game", "deviceId": "{0.0.0.0}.{out-1}" },
            { "id": "mic", "deviceId": "{0.0.1.0}.{mic-fifine}" }
        ]);
        let selected = json!([
            { "id": "cfg-alias-boom", "virtualAudioDevice": "chatCapture" }
        ]);

        let resolved = resolve_profiles(&devices, &configs);
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].spec.key, "fifine");
        assert_eq!(resolved[0].device_id, "{0.0.1.0}.{mic-fifine}");
        // Deve preferir o termo mais específico ("alias pro - boom arm") antes do fallback.
        assert_eq!(resolved[0].config_id.as_deref(), Some("cfg-alias-boom"));

        assert_eq!(resolved[1].spec.key, "fuxi");
        assert_eq!(resolved[1].device_id, "{0.0.1.0}.{mic-fuxi}");
        // Sem "broadcast high pitch", deve cair no fallback "broadcast".
        assert_eq!(resolved[1].config_id.as_deref(), Some("cfg-broadcast"));

        let state = build_state(
            &resolved,
            current_mic_device(&redirections).as_deref(),
            selected_chat_config(&selected).as_deref(),
        );
        assert!(state.available);
        assert_eq!(state.switching, None);
        assert_eq!(state.profiles.len(), 2);
        assert!(state.profiles[0].active);
        assert!(!state.profiles[1].active);
    }

    #[test]
    fn empty_devices_returns_unavailable_state() {
        let devices = json!([]);
        let configs = json!([]);
        let resolved = resolve_profiles(&devices, &configs);
        let state = build_state(&resolved, None, None);
        assert!(!state.available);
        assert!(state.profiles.is_empty());
    }
}
