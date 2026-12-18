//! Backend real do Windows.
//!
//! - Volume geral e por aplicativo: WASAPI (as mesmas APIs do Mixer de Volume).
//! - "Tocando agora" e botões de mídia: Global System Media Transport Controls
//!   (o mesmo sistema que o Windows usa no flyout de mídia).
//! - Troca de saída de som e de microfone: a interface `IPolicyConfig`, a mesma
//!   que as configurações de som do Windows usam.

use super::game::GameWatcher;
use super::sysmon::{SystemMonitor, TempRead, Wanted};
use super::{AppIcon, Command, Device, Game, Media, Session, Shared, Snapshot, System, VolumeKey, Wake};
use crate::settings::Settings;
use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::{Interface, Result, GUID, PCWSTR, PWSTR};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as MediaSession,
    GlobalSystemMediaTransportControlsSessionManager as MediaManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as PlaybackStatus,
};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS,
};
use windows::Win32::Media::Audio::Endpoints::{IAudioEndpointVolume, IAudioMeterInformation};
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eMultimedia, eRender, AudioSessionStateActive, AudioSessionStateExpired,
    AudioSessionStateInactive, EDataFlow, IAudioSessionControl, IAudioSessionControl2, IAudioSessionManager2,
    IMMDevice, IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Shell::{SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON};
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, DrawIconEx, DI_NORMAL, HICON};

// O backend acorda em intervalos ("voltas"). Quanto menos voltas e quanto
// menos coisa em cada uma, menos CPU a ilha gasta.

/// Com som tocando ou o painel aberto: os medidores precisam de leituras frequentes.
const FAST: Duration = Duration::from_millis(33);
/// Em repouso: só acompanha o volume (para o aviso das teclas de volume) e
/// percebe quando um som começa.
const SLOW: Duration = Duration::from_millis(100);
/// Com a ilha 100% escondida (auto-hide) e o painel fechado: só acompanha
/// volume externo e detecção leve de jogo.
const HIDDEN: Duration = Duration::from_millis(250);
/// CPU, RAM, GPU e detecção de jogo.
const SYSTEM_EVERY: Duration = Duration::from_millis(1000);
/// Detecção leve de jogo quando a ilha está escondida.
const HIDDEN_GAME_EVERY: Duration = Duration::from_millis(1500);
/// Lista de apps com som. Só é lida com o painel aberto.
const SESSIONS_EVERY: Duration = Duration::from_millis(1000);
/// Com o painel fechado basta notar a troca de fone/caixa de som.
const DEVICE_EVERY: Duration = Duration::from_millis(2000);
/// Depois de perder o dispositivo, espera um pouco antes de procurar outro.
const DEVICE_RETRY: Duration = Duration::from_millis(250);
const MEDIA_EVERY: Duration = Duration::from_millis(1000);
const MEDIA_EVERY_OPEN: Duration = Duration::from_millis(500);
/// Depois de um play/pause, o Windows leva um instante para refletir a mudança.
const MEDIA_AFTER_COMMAND: Duration = Duration::from_millis(150);
/// Lista de saídas e microfones. Só é lida com o painel aberto; assim percebe
/// um fone conectado ou desconectado sem gastar nada com o painel fechado.
const DEVICES_EVERY: Duration = Duration::from_millis(2000);
/// Pico de áudio a partir do qual consideramos que há som tocando.
const SOUND: f32 = 0.005;
/// Sem som por este tempo, o backend volta ao ritmo de repouso.
const SOUND_LINGER: Duration = Duration::from_millis(1500);
/// Diferença de volume que conta como mudança (a mesma que a interface usa).
const VOLUME_STEP: f32 = 0.004;
/// Tamanho (em pixels) dos ícones extraídos dos executáveis para o mixer.
const ICON_SIZE: i32 = 32;
/// Máximo de executáveis guardados no cache de ícones para limitar memória.
const ICON_CACHE_LIMIT: usize = 64;

/// Um fluxo de áudio de um processo. Um app pode ter vários (ex.: Chrome, Discord).
struct Stream {
    name: String,
    icon: Option<AppIcon>,
    control: IAudioSessionControl,
    volume: ISimpleAudioVolume,
    meter: IAudioMeterInformation,
}

/// O dispositivo de saída padrão.
struct Audio {
    /// Identificador do dispositivo, para notar quando o padrão muda.
    id: Vec<u16>,
    device: IMMDevice,
    endpoint: IAudioEndpointVolume,
    meter: IAudioMeterInformation,
    /// Vazio enquanto o painel está fechado.
    streams: Vec<Stream>,
}

// Fica num módulo à parte só para os nomes das funções seguirem os do Windows.
mod policy {
    #![allow(non_snake_case)]
    use windows::core::{HRESULT, PCWSTR};
    use windows::Win32::Media::Audio::ERole;
    use windows_core::{IUnknown, IUnknown_Vtbl};

    /// Interface do Windows que escolhe o dispositivo padrão. Não é documentada,
    /// mas é a que as próprias configurações de som usam (e programas como
    /// EarTrumpet e SoundSwitch), estável desde o Windows 7.
    ///
    /// Só `SetDefaultEndpoint` é usada; as outras estão aqui para que ela fique na
    /// posição certa da tabela de funções.
    #[windows_core::interface("f8679f50-850a-41cf-9c72-430f290290c8")]
    pub unsafe trait IPolicyConfig: IUnknown {
        fn GetMixFormat(&self, id: PCWSTR, format: *mut *mut std::ffi::c_void) -> HRESULT;
        fn GetDeviceFormat(&self, id: PCWSTR, default: i32, format: *mut *mut std::ffi::c_void) -> HRESULT;
        fn ResetDeviceFormat(&self, id: PCWSTR) -> HRESULT;
        fn SetDeviceFormat(&self, id: PCWSTR, endpoint: *mut std::ffi::c_void, mix: *mut std::ffi::c_void) -> HRESULT;
        fn GetProcessingPeriod(&self, id: PCWSTR, default: i32, period: *mut i64, minimum: *mut i64) -> HRESULT;
        fn SetProcessingPeriod(&self, id: PCWSTR, period: *mut i64) -> HRESULT;
        fn GetShareMode(&self, id: PCWSTR, mode: *mut std::ffi::c_void) -> HRESULT;
        fn SetShareMode(&self, id: PCWSTR, mode: *mut std::ffi::c_void) -> HRESULT;
        fn GetPropertyValue(&self, id: PCWSTR, key: *const std::ffi::c_void, value: *mut std::ffi::c_void) -> HRESULT;
        fn SetPropertyValue(&self, id: PCWSTR, key: *const std::ffi::c_void, value: *mut std::ffi::c_void) -> HRESULT;
        fn SetDefaultEndpoint(&self, id: PCWSTR, role: ERole) -> HRESULT;
        fn SetEndpointVisibility(&self, id: PCWSTR, visible: i32) -> HRESULT;
    }

    /// (As funções geradas para a interface só são visíveis aqui dentro.)
    pub unsafe fn set_default_endpoint(policy: &IPolicyConfig, id: PCWSTR, role: ERole) -> HRESULT {
        policy.SetDefaultEndpoint(id, role)
    }
}
use policy::IPolicyConfig;

const POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

pub fn run(state: Shared, rx: Receiver<Command>, wake: Wake) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    let mut processes: HashMap<u32, (String, String)> = HashMap::new();
    let mut icons: HashMap<String, Option<AppIcon>> = HashMap::new();
    let mut enumerator: Option<IMMDeviceEnumerator> = None;
    let mut audio: Option<Audio> = None;
    let mut media_mgr: Option<MediaManager> = None;
    let mut media: Option<Media> = None;
    let mut monitor = SystemMonitor::new();
    let mut system = System::default();
    let mut games = GameWatcher::new();
    let mut game: Option<Game> = None;
    // Para diagnóstico: escreve as leituras no stderr.
    let debug_system = std::env::var_os("ISLANDBAR_DEBUG_SYSMON").is_some();
    // Para o teste visual (a máquina do GitHub não tem som): mostra
    // dispositivos de mentira quando não há nenhum de verdade.
    let fake_devices = std::env::var_os("ISLANDBAR_DEBUG_DEVICES").is_some();
    let mut outputs: Vec<Device> = Vec::new();
    let mut inputs: Vec<Device> = Vec::new();

    // O painel está aberto? A ilha está visível? (A interface avisa.)
    let mut panel = false;
    let mut visible = true;
    // O que aparece na ilha e se o cartão inicial está aberto (a interface avisa).
    let mut settings = Settings::default();
    let mut welcome = false;
    // Cópia local do último Snapshot publicado para evitar alocar quando nada mudou.
    let mut snap = Snapshot::default();
    let empty_gpu: HashMap<u32, f32> = HashMap::new();
    // Quando cada leitura periódica deve acontecer de novo.
    let start = Instant::now();
    let (mut audio_due, mut system_due, mut media_due, mut next_tick) = (start, start, start, start);
    let mut devices_due = start;
    let mut last_sound: Option<Instant> = None;
    let mut had_sound = false;
    // Volume que a interface já viu (para acordá-la quando ele mudar).
    let mut seen_volume: Option<(f32, bool)> = None;

    loop {
        // Dorme até a próxima volta. Um comando da interface acorda na hora.
        loop {
            let now = Instant::now();
            if now >= next_tick {
                break;
            }
            match rx.recv_timeout(next_tick - now) {
                Ok(Command::Panel(open)) => {
                    panel = open;
                    if open {
                        // Busca agora mesmo o que só o painel mostra.
                        (audio_due, system_due, media_due, devices_due, next_tick) = (now, now, now, now, now);
                    }
                }
                Ok(Command::Visible(shown)) => {
                    visible = shown;
                    if shown {
                        // Voltou a ficar visível: atualiza áudio, sistema e mídia na hora.
                        (audio_due, system_due, media_due, next_tick) = (now, now, now, now);
                    }
                }
                Ok(Command::Stats { settings: new, welcome: open }) => {
                    (settings, welcome) = (new, open);
                    // Lê já, com a escolha nova (o cartão mostra os sensores na hora).
                    (system_due, next_tick) = (now, now);
                }
                Ok(Command::VolumeKey(key)) => {
                    if let Some(audio) = &audio {
                        if let Err(err) = unsafe { volume_key(audio, key) } {
                            crate::perf::line(format!("islandbar: tecla de volume falhou: {err}"));
                        }
                    }
                    // Lê o volume novo já: a ilha mostra o aviso sem esperar.
                    next_tick = now;
                }
                Ok(Command::SetDevice(id)) => {
                    if let Err(err) = unsafe { set_default_device(&id) } {
                        crate::perf::line(format!("islandbar: não deu para trocar o dispositivo: {err}"));
                    }
                    // Abre o dispositivo novo e relê a lista já na próxima volta.
                    (audio_due, devices_due, next_tick) = (now, now, now);
                }
                Ok(cmd) => {
                    if matches!(cmd, Command::PlayPause | Command::Next | Command::Prev) {
                        media_due = now + MEDIA_AFTER_COMMAND;
                    }
                    let _ = unsafe { apply(cmd, audio.as_ref(), media_mgr.as_ref()) };
                }
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        let now = Instant::now();
        let awake = visible || panel || welcome;

        // Dispositivo de saída e, com o painel aberto, a lista de apps. Assim a
        // gente acompanha apps abrindo/fechando e troca de fone/caixa de som.
        if now >= audio_due {
            audio_due = now + if panel { SESSIONS_EVERY } else { DEVICE_EVERY };
            if unsafe { refresh_audio(&mut enumerator, &mut audio, &mut processes, &mut icons, panel) }.is_err() {
                audio = None;
            }
            super::keys::set_audio_ready(audio.is_some());
            crate::perf::add_section("audio", now);
        }

        // Algo que a interface mostra mudou nesta volta?
        let mut changed = false;

        // Saídas e microfones (só aparecem no painel).
        if panel && now >= devices_due {
            devices_due = now + DEVICES_EVERY;
            let started = Instant::now();
            let read = |flow| match enumerator.as_ref() {
                Some(enumerator) => unsafe { list_devices(enumerator, flow) }.unwrap_or_default(),
                None => Vec::new(),
            };
            let (mut now_outputs, mut now_inputs) = (read(eRender), read(eCapture));
            if fake_devices && now_outputs.is_empty() && now_inputs.is_empty() {
                now_outputs = fake_list(&["Fones de ouvido (Teste)", "TV (HDMI)", "Alto-falantes (Teste)"]);
                now_inputs = fake_list(&["Microfone (Teste)", "Webcam (Teste)"]);
            }
            if now_outputs != outputs || now_inputs != inputs {
                (outputs, inputs) = (now_outputs, now_inputs);
                changed = true;
            }
            crate::perf::add_section("audio", started);
        }

        if now >= system_due {
            if awake {
                system_due = now + SYSTEM_EVERY;
                let started = Instant::now();
                let fullscreen = games.look();
                crate::perf::add_section("game", started);
                // A GPU aparece no painel, no modo jogo e, se escolhida, na pílula
                // (sem música). A temperatura, no painel e onde foi escolhida.
                let pill_stats = media.is_none() || fullscreen;
                let temp = if welcome {
                    TempRead::All
                } else if panel || (settings.show_temp && pill_stats) {
                    TempRead::Pick(settings.temp)
                } else {
                    TempRead::Off
                };
                let wanted = Wanted { gpu: panel || welcome || fullscreen || (media.is_none() && settings.gpu), temp };
                system = monitor.read(wanted);
                let started = Instant::now();
                game = games.update(&monitor.gpu_by_pid);
                crate::perf::add_section("game", started);
                changed = true;
                crate::perf::record_backend_thread();
                if debug_system {
                    crate::perf::line(format!("{system:?} game={game:?} audio={} {wanted:?}", audio.is_some()));
                }
            } else {
                // Ilha escondida: pula sysmon (CPU/GPU/RAM/temp) e mantém só a detecção leve de jogo.
                system_due = now + HIDDEN_GAME_EVERY;
                let started = Instant::now();
                let _ = games.look();
                let next_game = games.update(&empty_gpu);
                crate::perf::add_section("game", started);
                if next_game != game {
                    game = next_game;
                    changed = true;
                }
            }
        }

        if awake && now >= media_due {
            media_due = now + if panel { MEDIA_EVERY_OPEN } else { MEDIA_EVERY };
            let started = Instant::now();
            if media_mgr.is_none() {
                media_mgr = MediaManager::RequestAsync().and_then(|op| op.join()).ok();
            }
            let current = media_mgr.as_ref().and_then(|m| read_media(m).ok());
            if current != media {
                media = current;
                changed = true;
            }
            crate::perf::add_section("media", started);
        }

        // Volume e pico do som: com a ilha escondida, só acompanha volume/mudo.
        let started = Instant::now();
        let master = match audio.as_ref().map(|a| unsafe { read_master(a, awake) }) {
            Some(Ok(master)) => Some(master),
            Some(Err(_)) => {
                // O dispositivo sumiu (fone desconectado...): procura outro logo.
                audio = None;
                audio_due = now + DEVICE_RETRY;
                None
            }
            None => None,
        };
        // O volume e o pico de cada app só interessam com o painel aberto.
        let sessions = if panel { audio.as_ref().map(|a| unsafe { read_sessions(a) }) } else { None };
        crate::perf::add_section("volume", started);

        let peak = if awake { master.map_or(0.0, |(_, _, peak)| peak) } else { 0.0 };
        let sound = awake && peak > SOUND;
        if sound {
            last_sound = Some(now);
        } else if !awake {
            last_sound = None;
        }
        // No modo jogo a ilha fica quieta: não dança com o som.
        let quiet = !awake || (game.is_some() && !panel);
        if sound && !had_sound && !quiet {
            changed = true;
        }
        had_sound = sound;

        if let Some((volume, muted, _)) = master {
            let moved = seen_volume.is_none_or(|(v, m)| (v - volume).abs() > VOLUME_STEP || m != muted);
            if moved {
                seen_volume = Some((volume, muted));
                changed = true;
            }
        }

        let started = Instant::now();
        let mut publish = changed;
        if let Some((volume, muted, peak)) = master {
            if (snap.master - volume).abs() > f32::EPSILON
                || snap.master_muted != muted
                || (snap.master_peak - peak).abs() > f32::EPSILON
            {
                snap.master = volume;
                snap.master_muted = muted;
                snap.master_peak = peak;
                publish = true;
            }
        } else if snap.master_peak != 0.0 {
            snap.master_peak = 0.0;
            publish = true;
        }
        if let Some(sessions) = sessions {
            snap.sessions = sessions;
            publish = true;
        }
        if changed {
            snap.outputs.clone_from(&outputs);
            snap.inputs.clone_from(&inputs);
            snap.system = system;
            snap.game.clone_from(&game);
            snap.media.clone_from(&media);
        }
        if publish {
            if let Ok(mut shared) = state.lock() {
                *shared = Arc::new(snap.clone());
            }
        }

        if changed {
            wake();
        }
        crate::perf::add_section("other", started);

        crate::perf::add_backend_busy(now);
        let lively = panel || (!quiet && last_sound.is_some_and(|at| now - at < SOUND_LINGER));
        next_tick = now
            + if !awake {
                HIDDEN
            } else if lively {
                FAST
            } else {
                SLOW
            };
    }
}

/// Abre o dispositivo de saída padrão (só se ele mudou) e, se pedido, lista
/// os apps que estão tocando som nele.
unsafe fn refresh_audio(
    enumerator: &mut Option<IMMDeviceEnumerator>,
    audio: &mut Option<Audio>,
    processes: &mut HashMap<u32, (String, String)>,
    icons: &mut HashMap<String, Option<AppIcon>>,
    with_sessions: bool,
) -> Result<()> {
    let enumerator = match enumerator {
        Some(enumerator) => enumerator,
        None => enumerator.insert(CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?),
    };
    let device = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia)?;
    let id = device.GetId()?;
    let wide = id.as_wide();
    let changed = audio.as_ref().is_none_or(|a| a.id.as_slice() != wide);
    let id_text = changed.then(|| wide.to_vec());
    CoTaskMemFree(Some(id.0 as *const std::ffi::c_void));

    if let Some(id_text) = id_text {
        *audio = Some(Audio {
            id: id_text,
            endpoint: device.Activate(CLSCTX_ALL, None)?,
            meter: device.Activate(CLSCTX_ALL, None)?,
            device,
            streams: Vec::new(),
        });
    }
    let Some(audio) = audio else { return Ok(()) };
    audio.streams = if with_sessions { list_streams(&audio.device, processes, icons)? } else { Vec::new() };
    Ok(())
}

unsafe fn list_streams(
    device: &IMMDevice,
    processes: &mut HashMap<u32, (String, String)>,
    icons: &mut HashMap<String, Option<AppIcon>>,
) -> Result<Vec<Stream>> {
    // O gerenciador é aberto de novo a cada vez: um já aberto não enxerga os
    // apps que começaram a tocar depois.
    let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
    let list = manager.GetSessionEnumerator()?;
    let mut streams = Vec::new();
    let mut pids = Vec::new();
    for i in 0..list.GetCount()? {
        let Ok(control) = list.GetSession(i) else { continue };
        let state = control.GetState().ok();
        if state == Some(AudioSessionStateExpired) {
            continue;
        }
        let Ok(control2) = control.cast::<IAudioSessionControl2>() else { continue };
        let pid = control2.GetProcessId().unwrap_or(0);
        let (name, icon) = if pid == 0 {
            ("Sons do sistema".to_string(), None)
        } else if let Some((name, path)) = processes.get(&pid) {
            pids.push(pid);
            (name.clone(), cached_icon(icons, path))
        } else if let Some((name, path)) = process_info(pid) {
            let icon = cached_icon(icons, &path);
            processes.insert(pid, (name.clone(), path));
            pids.push(pid);
            (name, icon)
        } else if state == Some(AudioSessionStateInactive) {
            // Sessão fantasma: o processo já encerrou e não há som tocando.
            continue;
        } else {
            // Processo ativo inacessível (ex.: elevado): tenta extrair o nome do identificador WASAPI.
            let name = session_exe_name(&control2).unwrap_or_else(|| format!("PID {pid}"));
            (name, None)
        };
        let (Ok(volume), Ok(meter)) = (control.cast::<ISimpleAudioVolume>(), control.cast::<IAudioMeterInformation>())
        else {
            continue;
        };
        streams.push(Stream { name, icon, control, volume, meter });
    }
    // Esquece os programas que fecharam: o Windows reaproveita os números
    // (PIDs), e um nome antigo acabaria aparecendo em outro programa.
    processes.retain(|pid, _| pids.contains(pid));
    Ok(streams)
}

/// (volume, mudo, pico) do dispositivo de saída. Pula a leitura de pico quando `read_peak` é `false`.
unsafe fn read_master(audio: &Audio, read_peak: bool) -> Result<(f32, bool, f32)> {
    let volume = audio.endpoint.GetMasterVolumeLevelScalar()?;
    let muted = audio.endpoint.GetMute()?.as_bool();
    let peak = if read_peak { audio.meter.GetPeakValue().unwrap_or(0.0) } else { 0.0 };
    Ok((volume, muted, peak))
}

unsafe fn read_sessions(audio: &Audio) -> Vec<Session> {
    struct Group {
        icon: Option<AppIcon>,
        list: Vec<(bool, f32, bool, f32)>,
    }

    let mut grouped: HashMap<String, Group> = HashMap::new();
    for stream in &audio.streams {
        let active = stream.control.GetState() == Ok(AudioSessionStateActive);
        let volume = stream.volume.GetMasterVolume().unwrap_or(0.0);
        let muted = stream.volume.GetMute().map(|b| b.as_bool()).unwrap_or(false);
        let peak = stream.meter.GetPeakValue().unwrap_or(0.0);
        let entry = grouped.entry(stream.name.clone()).or_insert_with(|| Group { icon: None, list: Vec::new() });
        if entry.icon.is_none() && stream.icon.is_some() {
            entry.icon = stream.icon.clone();
        }
        entry.list.push((active, volume, muted, peak));
    }

    // Apps como o Discord criam múltiplos fluxos (voz, notificações, Electron) onde
    // um fluxo novo ou ocioso pode ficar em 100% enquanto o fluxo real está mais
    // baixo. Priorizamos o fluxo ativo com áudio e, sem ele, o menor volume.
    let mut sessions: Vec<Session> = grouped
        .into_iter()
        .map(|(name, Group { icon, list })| {
            let peak = list.iter().map(|s| s.3).reduce(f32::max).unwrap_or(0.0);
            let has_active = list.iter().any(|s| s.0);
            let playing_active = list.iter().filter(|s| s.0 && s.3 > SOUND).max_by(|a, b| a.3.total_cmp(&b.3));
            let volume = if let Some((_, vol, _, _)) = playing_active {
                *vol
            } else if has_active {
                list.iter().filter(|s| s.0).map(|s| s.1).reduce(f32::min).unwrap_or(0.0)
            } else {
                list.iter().map(|s| s.1).reduce(f32::min).unwrap_or(0.0)
            };
            let muted = if has_active { list.iter().filter(|s| s.0).all(|s| s.2) } else { list.iter().all(|s| s.2) };
            Session { name, volume, muted, peak, icon }
        })
        .collect();
    sessions.sort_by_cached_key(|s| s.name.to_lowercase());
    sessions
}

/// Faz o que o Windows faria com a tecla: o volume anda de 2 em 2, subir tira
/// do mudo, e a tecla de mudo liga e desliga.
unsafe fn volume_key(audio: &Audio, key: VolumeKey) -> Result<()> {
    let no_ctx = std::ptr::null();
    let muted = audio.endpoint.GetMute()?.as_bool();
    if key == VolumeKey::Mute {
        return audio.endpoint.SetMute(!muted, no_ctx);
    }
    let steps = (audio.endpoint.GetMasterVolumeLevelScalar()? * 50.0).round();
    let steps = if key == VolumeKey::Up { steps + 1.0 } else { steps - 1.0 };
    audio.endpoint.SetMasterVolumeLevelScalar((steps / 50.0).clamp(0.0, 1.0), no_ctx)?;
    if key == VolumeKey::Up && muted {
        audio.endpoint.SetMute(false, no_ctx)?;
    }
    Ok(())
}

unsafe fn apply(cmd: Command, audio: Option<&Audio>, media: Option<&MediaManager>) -> Result<()> {
    let no_ctx = std::ptr::null();
    match cmd {
        Command::SetMaster(v) => {
            if let Some(a) = audio {
                a.endpoint.SetMasterVolumeLevelScalar(v.clamp(0.0, 1.0), no_ctx)?;
            }
        }
        Command::ToggleMasterMute => {
            if let Some(a) = audio {
                let muted = a.endpoint.GetMute()?.as_bool();
                a.endpoint.SetMute(!muted, no_ctx)?;
            }
        }
        Command::SetSession(name, v) => {
            for s in audio.iter().flat_map(|a| &a.streams).filter(|s| s.name == name) {
                let _ = s.volume.SetMasterVolume(v.clamp(0.0, 1.0), no_ctx);
            }
        }
        Command::ToggleSessionMute(name) => {
            let streams: Vec<&Stream> = audio.iter().flat_map(|a| &a.streams).filter(|s| s.name == name).collect();
            let all_muted = streams.iter().all(|s| s.volume.GetMute().map(|b| b.as_bool()).unwrap_or(false));
            for s in streams {
                let _ = s.volume.SetMute(!all_muted, no_ctx);
            }
        }
        Command::PlayPause => {
            current_session(media)?.TryTogglePlayPauseAsync()?;
        }
        Command::Next => {
            current_session(media)?.TrySkipNextAsync()?;
        }
        Command::Prev => {
            current_session(media)?.TrySkipPreviousAsync()?;
        }
        // Tratados no laço principal.
        Command::Panel(_)
        | Command::Visible(_)
        | Command::Stats { .. }
        | Command::SetDevice(_)
        | Command::VolumeKey(_) => {}
    }
    Ok(())
}

/// Saídas (`eRender`) ou microfones (`eCapture`) ligados agora, marcando o
/// que o Windows está usando.
unsafe fn list_devices(enumerator: &IMMDeviceEnumerator, flow: EDataFlow) -> Result<Vec<Device>> {
    let default = enumerator.GetDefaultAudioEndpoint(flow, eConsole).and_then(|d| device_id(&d)).ok();
    let collection = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
    let mut devices = Vec::new();
    for i in 0..collection.GetCount()? {
        let Ok(device) = collection.Item(i) else { continue };
        let Ok(id) = device_id(&device) else { continue };
        let name = device_name(&device).unwrap_or_else(|_| "Dispositivo".to_string());
        devices.push(Device { default: default.as_ref() == Some(&id), id, name });
    }
    Ok(devices)
}

unsafe fn device_id(device: &IMMDevice) -> Result<String> {
    let id = device.GetId()?;
    let text = id.to_string();
    CoTaskMemFree(Some(id.0 as *const std::ffi::c_void));
    Ok(text.unwrap_or_default())
}

/// Nome como aparece nas configurações de som, ex.: "Fones de ouvido (Realtek(R) Audio)".
unsafe fn device_name(device: &IMMDevice) -> Result<String> {
    let store = device.OpenPropertyStore(STGM_READ)?;
    let value = store.GetValue(&PKEY_Device_FriendlyName)?;
    let text = PropVariantToStringAlloc(&value)?;
    let name = text.to_string().unwrap_or_default();
    CoTaskMemFree(Some(text.0 as *const std::ffi::c_void));
    Ok(name)
}

/// Faz o Windows usar este dispositivo para tudo: jogos e música (`eConsole`,
/// `eMultimedia`) e chamadas (`eCommunications`).
unsafe fn set_default_device(id: &str) -> Result<()> {
    if id.starts_with("fake-") {
        return Ok(());
    }
    let policy: IPolicyConfig = CoCreateInstance(&POLICY_CONFIG_CLIENT, None, CLSCTX_ALL)?;
    let wide: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
    for role in [eConsole, eMultimedia, eCommunications] {
        policy::set_default_endpoint(&policy, PCWSTR(wide.as_ptr()), role).ok()?;
    }
    Ok(())
}

/// Dispositivos de mentira para o teste visual; o primeiro está em uso.
fn fake_list(names: &[&str]) -> Vec<Device> {
    names
        .iter()
        .enumerate()
        .map(|(i, name)| Device { id: format!("fake-{i}-{name}"), name: name.to_string(), default: i == 0 })
        .collect()
}

fn current_session(manager: Option<&MediaManager>) -> Result<MediaSession> {
    manager.ok_or_else(windows::core::Error::empty)?.GetCurrentSession()
}

fn read_media(manager: &MediaManager) -> Result<Media> {
    let session = manager.GetCurrentSession()?;
    let props = session.TryGetMediaPropertiesAsync()?.join()?;
    let playing = session.GetPlaybackInfo()?.PlaybackStatus()? == PlaybackStatus::Playing;
    Ok(Media { title: props.Title()?.to_string(), artist: props.Artist()?.to_string(), playing })
}

/// "C:\...\chrome.exe" -> Some(("Chrome", "C:\...\chrome.exe"))
fn process_info(pid: u32) -> Option<(String, String)> {
    let path = unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(handle);
        ok.ok()?;
        String::from_utf16_lossy(&buf[..len as usize])
    };
    let name = friendly_exe_name(&path).unwrap_or_else(|| format!("PID {pid}"));
    Some((name, path))
}

/// Tenta extrair o nome amigável do `.exe` a partir do identificador WASAPI da sessão.
unsafe fn session_exe_name(control2: &IAudioSessionControl2) -> Option<String> {
    let id = control2.GetSessionIdentifier().ok()?;
    let text = id.to_string().ok();
    CoTaskMemFree(Some(id.0 as *const std::ffi::c_void));
    text.as_deref().and_then(exe_name_from_session_id)
}

/// Extrai o nome amigável (inicial maiúscula, sem extensão) de um caminho de executável.
fn friendly_exe_name(path: &str) -> Option<String> {
    let file = path.rsplit(['\\', '/']).next()?.trim();
    if file.is_empty() {
        return None;
    }
    let stem = std::path::Path::new(file).file_stem().and_then(|s| s.to_str()).unwrap_or(file);
    let mut chars = stem.chars();
    let first = chars.next()?;
    Some(first.to_uppercase().chain(chars).collect())
}

/// Extrai o nome amigável do `.exe` a partir do identificador de sessão WASAPI
/// (ex.: `"{...}|\Device\HarddiskVolume3\...\brave.exe%b{...}"` -> `Some("Brave")`).
fn exe_name_from_session_id(id: &str) -> Option<String> {
    let (_, after_pipe) = id.split_once('|')?;
    let raw_path = after_pipe.split_once("%b").map_or(after_pipe, |(path, _)| path).trim();
    let file = raw_path.rsplit(['\\', '/']).next()?;
    let has_exe = std::path::Path::new(file).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
    if !has_exe {
        return None;
    }
    friendly_exe_name(file)
}

/// Busca o ícone no cache por caminho do `.exe`, extraindo apenas na primeira vez.
fn cached_icon(icons: &mut HashMap<String, Option<AppIcon>>, path: &str) -> Option<AppIcon> {
    if let Some(cached) = icons.get(path) {
        return cached.clone();
    }
    if icons.len() >= ICON_CACHE_LIMIT {
        icons.clear();
    }
    let icon = extract_exe_icon(path);
    icons.insert(path.to_string(), icon.clone());
    icon
}

/// Extrai o ícone 32×32 de um executável (`.exe`) em formato RGBA8.
fn extract_exe_icon(path: &str) -> Option<AppIcon> {
    let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
    let mut shfi = SHFILEINFOW::default();
    let ok = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut shfi),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        )
    };
    if ok == 0 || shfi.hIcon.is_invalid() {
        return None;
    }
    let hicon = shfi.hIcon;
    let icon = unsafe { render_icon_rgba(hicon) };
    let _ = unsafe { DestroyIcon(hicon) };
    icon
}

/// Desenha um `HICON` em um DIB 32×32 top-down e devolve os pixels em RGBA8.
unsafe fn render_icon_rgba(hicon: HICON) -> Option<AppIcon> {
    let hdc = CreateCompatibleDC(None);
    if hdc.is_invalid() {
        return None;
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: ICON_SIZE,
            biHeight: -ICON_SIZE,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    let bitmap = match CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
        Ok(bmp) if !bmp.is_invalid() && !bits.is_null() => bmp,
        Ok(bmp) => {
            if !bmp.is_invalid() {
                let _ = DeleteObject(bmp.into());
            }
            let _ = DeleteDC(hdc);
            return None;
        }
        Err(_) => {
            let _ = DeleteDC(hdc);
            return None;
        }
    };

    let old = SelectObject(hdc, bitmap.into());
    if old.is_invalid() {
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(hdc);
        return None;
    }

    let byte_len = (ICON_SIZE * ICON_SIZE * 4) as usize;
    std::ptr::write_bytes(bits.cast::<u8>(), 0, byte_len);

    let drawn = DrawIconEx(hdc, 0, 0, hicon, ICON_SIZE, ICON_SIZE, 0, None, DI_NORMAL).is_ok();
    let rgba = drawn.then(|| {
        let bgra = std::slice::from_raw_parts(bits.cast::<u8>(), byte_len);
        bgra_to_rgba(bgra)
    });

    let _ = SelectObject(hdc, old);
    let _ = DeleteObject(bitmap.into());
    let _ = DeleteDC(hdc);

    rgba.map(|rgba| AppIcon { width: ICON_SIZE as u32, height: ICON_SIZE as u32, rgba })
}

/// Converte pixels BGRA para RGBA8; ícones legados sem alpha ganham alpha=255 nos pixels visíveis.
fn bgra_to_rgba(bgra: &[u8]) -> Arc<[u8]> {
    let mut rgba = Vec::with_capacity(bgra.len());
    let mut any_alpha = false;
    for px in bgra.as_chunks::<4>().0 {
        let a = px[3];
        any_alpha |= a != 0;
        rgba.extend_from_slice(&[px[2], px[1], px[0], a]);
    }
    if !any_alpha {
        for px in rgba.as_chunks_mut::<4>().0 {
            if px[0] != 0 || px[1] != 0 || px[2] != 0 {
                px[3] = 255;
            }
        }
    }
    Arc::from(rgba)
}

#[cfg(test)]
mod tests {
    use super::exe_name_from_session_id;

    #[test]
    fn extrai_nome_de_identificador_wasapi_real() {
        let id = concat!(
            r"{0.0.0.00000000}.{11111111-2222-3333-4444-555555555555}|",
            r"\Device\HarddiskVolume3\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe",
            r"%b{00000000-0000-0000-0000-000000000000}",
        );
        assert_eq!(exe_name_from_session_id(id).as_deref(), Some("Brave"));

        let upper = r"{0.0.0.00000000}.{abc}|#\Device\HarddiskVolume3\Apps\Discord.EXE%b{def}";
        assert_eq!(exe_name_from_session_id(upper).as_deref(), Some("Discord"));
    }

    #[test]
    fn ignora_identificadores_vazios_ou_invalidos() {
        assert_eq!(exe_name_from_session_id(""), None);
        assert_eq!(exe_name_from_session_id("sem-pipe-brave.exe"), None);
        assert_eq!(exe_name_from_session_id(r"{0.0.0.00000000}.{abc}|#%b{def}"), None);
        assert_eq!(exe_name_from_session_id(r"{0.0.0.00000000}.{abc}|.exe%b{def}"), None);
        assert_eq!(exe_name_from_session_id(r"{0.0.0.00000000}.{abc}|\Device\HarddiskVolume3\dir\%b{def}"), None);
    }
}
