use crate::backups::{create_backup, list_backups, restore_backup, BackupRecord};
use crate::companion;
use crate::config::{
    AccountGroup, AccountProfile, AppSettings, CompanionProgram, Installation, LauncherConfig,
};
use crate::discord::{DiscordRpcWorker, DiscordStatus, PresenceSnapshot, DEFAULT_DISCORD_APP_ID};
use crate::discovery::{
    apply_linux_compositor_window_rect, close_live_ffxi_window_for_account,
    compute_multi_monitor_layout_rects, detect_linux_compositor, discover_ashita_inis,
    discover_environment_with_hints, discover_monitors, discover_windower_profiles,
    focus_linux_compositor_window, has_live_ffxi_window_for_account, has_polcore_dll,
    probe_game_compat_for_install, probe_pol_dir, probe_system_health,
    query_linux_compositor_ffxi_windows, query_linux_compositor_window_rect,
    query_x11_root_active_window, resolve_account_focus_states_with_titles, DiscoveredEnvironment,
    GameCompatReport, LinuxCompositor, MonitorInfo, SystemHealth, WaylandPlacement,
    WindowControlMode,
};
use crate::game_settings::{self, GameSettingsBackup};
use crate::graphics::{self, DgVoodooProgress, XIrisAddonStatus, XIrisUpdateState};
use crate::hotkeys::{
    BindingStatus, FiredHotkey, HotkeyAction, HotkeyEvent, HotkeyManager, KeyBinding, PadBinding,
};
#[cfg(windows)]
use crate::import::crystal_v1_data_dir;
use crate::import::{
    crystal_v1_data_dir_in, crystal_v1_root_dir, discover_playonline_member_files, forest_data_dir,
    import_from_crystal_v1, import_from_forest, import_from_playonline, ImportBundle,
};
use crate::installer::{
    prefix_has_dotnet48, probe_local_installer, resolve_ashita_install_dir,
    resolve_windower_install_dir, run_download_official_installer, run_download_windower4,
    run_extract_official_installer, run_install_ashita_v4, run_install_windower_linux_deps,
    run_official_setup, run_windower4_bootstrapper, InstallJobProgress, InstallStage,
    InstallerError, LocalInstallerStatus, ToolInstallProgress,
};
use crate::locale::UiLanguage;
use crate::logging::{prune_old_logs, sanitize_log_text, LogEntry, LogRing};
use crate::market::{self, MarketSearchResult};
use crate::news::{fallback_news, fetch_live_pol_news, NewsItem, NewsKind};
use crate::pol::{
    is_valid_pol_id, opaque_social_id, probe_playonline_endpoint, BlockedEntry, FriendEntry,
    MailFolder, MailMessage, PolSocialState, PolSocialStore, PresenceMode, SocialSnapshot,
};
use crate::pol_codecs::{discover_pol_portrait_dir, list_pol_portrait_sheets};
use crate::prefetch::{cancel_startup_prefetch, spawn_startup_prefetch};
use crate::prereqs::{self, PrereqComponent, PrereqJobProgress};
use crate::release::{self, ReleaseCheck, ReleaseUpdateState};
#[cfg(not(target_os = "windows"))]
use crate::runner;
use crate::sky::{local_greeting, VanaClock};
use crate::supervisor::{SessionEvent, Supervisor};
use crate::updater::{
    check_retail_updates, has_patch_ver_files, read_install_versions, run_parallel_retail_verify,
    run_retail_polp_repair, run_retail_polp_update, InstallUpdateStatus, UpdateJobProgress,
    UpdaterError,
};
use crate::vault::{generate_totp, AccountCredentials, CredentialVault, VaultError};
use crate::windows_desktop;
use crystal_ipc::{
    EcoMode, GraphicsWrapper, HookLayer, HostCommand, HostEvent, LaunchSpec, ParkSpec, Region,
    RetailAuthSpec, RuntimeStage, ServerTarget, Telemetry, VirtualGameConfig,
};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

/// High-level lamp state for any UI skin to render without knowing internal host details.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountLamp {
    Off,
    Ready,
    SignedIn,
    Working,
    Game,
    Code,
    Error,
}

/// Built-in controller presets replacing `FFXiPadConfig.exe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PadPreset {
    XInputDefault,
    SteamDeck,
    Disabled,
}

impl PadPreset {
    pub const fn label(self) -> &'static str {
        match self {
            Self::XInputDefault => "Xbox / XInput",
            Self::SteamDeck => "Steam Deck",
            Self::Disabled => "Disabled",
        }
    }

    pub const fn pad_mode_string(self) -> &'static str {
        match self {
            Self::XInputDefault => "1,1,1,1,1,1",
            Self::SteamDeck => "1,0,1,1,1,1",
            Self::Disabled => "0,0,0,0,0,0",
        }
    }

    pub const fn default_padsin(self) -> Option<&'static str> {
        match self {
            Self::Disabled => None,
            Self::XInputDefault | Self::SteamDeck => {
                Some(crate::gamepad::FFXI_XINPUT_DEFAULT_PADSIN_STR)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewsFilter {
    All,
    Updates,
    Events,
    Maintenance,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountSelectionFilter {
    All,
    None,
    Invert,
    InGame,
    Ready,
    SignedIn,
    NotSignedIn,
}

/// Waiting crash-recovery entry displayed in `Features -> Crash recovery` and above the Play bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrashedAccountView {
    pub account_id: String,
    pub display_name: String,
    pub reason: String,
    /// Countdown in seconds until automatic relaunch fires (when scheduled and not cancelled).
    pub relaunch_in_secs: Option<u64>,
}

/// Active Retail FFXI worlds paired with their FFXIAH server ID (`sid`).
pub const FFXIAH_SERVERS: &[(&str, u16)] = &[
    ("Asura", 28),
    ("Bahamut", 1),
    ("Bismarck", 25),
    ("Carbuncle", 6),
    ("Cerberus", 23),
    ("Fenrir", 7),
    ("Lakshmi", 27),
    ("Leviathan", 11),
    ("Odin", 12),
    ("Phoenix", 5),
    ("Quetzalcoatl", 16),
    ("Ragnarok", 20),
    ("Shiva", 2),
    ("Siren", 17),
    ("Sylph", 8),
    ("Valefor", 19),
];

/// Return the FFXIAH `sid` for a world name (defaults to Asura = 28).
pub fn ffxiah_server_id(world: &str) -> u16 {
    FFXIAH_SERVERS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(world.trim()))
        .map(|&(_, sid)| sid)
        .unwrap_or(28)
}

/// Actions dispatched from a UI or CLI frontend into the engine.
#[derive(Debug, Clone)]
pub enum EngineAction {
    ToggleTheme,
    TogglePrivacy,
    ToggleDiscordRpc,
    ToggleGlobalHotkeys,
    ToggleShowLookbar,
    ToggleCloseGamesInstantly,
    ToggleWarmStandby,
    TogglePreSignIn,
    ToggleKeepSignedIn,
    ToggleOfferRelaunch,
    ToggleAutoRelaunchCrashes,
    ToggleMuteBgBoxes,
    ToggleRecordPlaytime,
    ToggleRememberWindows,
    ToggleRestoreWindowsOnLaunch,
    ToggleRestoreWindowSize,
    ToggleBackupBeforeUpdate,
    CycleBackupKeepCount,
    SetLayoutPreset(String),
    SetLayoutMonitor(Option<usize>),
    ApplyLayoutNow,
    ForgetAccountWindow(usize),
    ResetAllWindowLayouts,
    SetAccountWindowRect {
        idx: usize,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        resize_live: bool,
    },
    NudgeAccountWindow {
        idx: usize,
        dx: i32,
        dy: i32,
    },
    SetKeyBinding {
        action: HotkeyAction,
        binding: Option<KeyBinding>,
    },
    SetPadBinding {
        action: HotkeyAction,
        binding: Option<PadBinding>,
    },
    SetPadSwapBindings {
        next: Option<PadBinding>,
        prev: Option<PadBinding>,
    },
    CycleAhServer,
    SetAhServer(String),
    SetNewsFilter(NewsFilter),
    RefreshNews,
    DiscoverInstalls,
    RecheckSystemHealth,
    InstallPrereq(PrereqComponent),
    CancelPrereqJob,
    OpenWindowsFeatures,
    ImportFromPlayOnline {
        path: Option<PathBuf>,
        region: Option<Region>,
    },
    ImportFromForest,
    SelectAccount(usize),
    StepSelectedAccount(isize),
    ToggleAccountPick(usize),
    TogglePickAll,
    SelectAccountsFilter(AccountSelectionFilter),
    SelectAccountsFilterAdd(AccountSelectionFilter),
    SelectAccountRange { from: usize, to: usize },
    SetAccountCheckedRange { from: usize, to: usize, checked: bool },
    SaveAccountGroup(String),
    RenameAccountGroup { group_id: String, new_name: String },
    ApplyAccountGroup(String),
    ApplyAccountGroupAdd(String),
    DeleteAccountGroup(String),
    CycleAccountEco(usize),
    SetAccountEco { idx: usize, mode: EcoMode },
    ToggleAccountMuteBg(usize),
    UpdateAccountHook { idx: usize, hook: HookLayer },
    SetAccountWindowerProfile { idx: usize, profile: Option<String> },
    SetAccountAshitaIni { idx: usize, ini: Option<String> },
    UpdateAccountIdentity {
        idx: usize,
        name: String,
        pol_id: String,
        install_id: String,
        target: ServerTarget,
    },
    SaveAccountCredentials {
        idx: usize,
        creds: AccountCredentials,
    },
    ClearAccountCredentials(usize),
    SetAccountAutoLogin { idx: usize, slot: Option<u8> },
    SetAccountPreSignIn { idx: usize, mode: Option<bool> },
    ToggleAccountIdleGuard(usize),
    ToggleAccountPadBlock(usize),
    SetAccountResolution { idx: usize, width: u32, height: u32 },
    SetAccountMenuResolution { idx: usize, size: Option<(u32, u32)> },
    ResetAccountGraphicsDefaults(usize),
    ResetAccountSoundDefaults(usize),
    SetAccountPortrait { idx: usize, portrait: Option<String> },
    SetAccountWindowMode { idx: usize, mode: u32 },
    SetAccountWindowPos { idx: usize, pos: Option<(i32, i32)> },
    SetAccountDword { idx: usize, key: String, value: u32 },
    SetInstallWrapper { install_id: String, wrapper: GraphicsWrapper },
    SetCustomGameDir(PathBuf),
    SetInstallProtonPath { install_id: String, path: Option<String> },
    ToggleAccountSound(usize),
    ApplyPadPreset { idx: usize, preset: PadPreset },
    TogglePadModeBit { idx: usize, bit: usize },
    SetAccountPadButton { idx: usize, slot: usize, code: i32 },
    SwapAccountPadConfirmCancel(usize),
    ResetAccountPadBindings(usize),
    MoveAccount { from: usize, to: usize },
    RemoveAccount(usize),
    CyclePickedHook,
    LaunchPicked,
    LaunchAll,
    LaunchOne(usize),
    PreSignInOne(usize),
    SignOutOne(usize),
    SignOutAllSignedIn,
    ShutdownOne(usize),
    SubmitOtp { idx: usize, code: String },
    FocusAccount(usize),
    AutoTileRunning,
    ShutdownPicked,
    ShutdownRunning,
    RelaunchCrashed(String),
    CancelScheduledRelaunch(String),
    DismissCrash(String),
    CreateBackupNow,
    RestoreBackup(String),
    AddAccount(Box<AccountProfile>),
    AddStarterRetailAccount,
    AddStarterPrivateAccount,
    VerifyInstall(String),
    CheckRetailUpdates,
    UpdateInstall {
        install_id: String,
        launch_after: Vec<usize>,
    },
    CancelUpdateJob,
    SyncPlatformDisplays(Vec<MonitorInfo>),
    RefreshMonitors,
    SetInstallerRegion(Region),
    SetInstallerDir(Option<String>),
    SetInstallPrefixDir(Option<String>),
    StartDownloadOfficialInstaller,
    StartExtractOfficialInstaller,
    StartRunOfficialSetup,
    CancelInstallJob,
    InstallWindower4,
    InstallWindowerLinuxDeps,
    RunWindowerSetup,
    InstallAshitaV4,
    CancelToolInstall,
    ExportLogs,
    OpenLogsFolder,
    SocialSelectAccount(String),
    SocialSignIn {
        account_id: String,
        otp: Option<String>,
    },
    SocialSignOut,
    SocialRefresh,
    SocialSetPresence(PresenceMode),
    SocialToggleApplyGroups,
    SocialCycleAutoAway,
    SocialAddFriend(String),
    SocialRemoveFriend(String),
    SocialBlockFriend(String),
    SocialUnblock(String),
    SocialSendMessage {
        peer_handle: String,
        subject: String,
        body: String,
    },
    SocialMarkThreadRead(String),
    SocialMarkMailRead(String),
    SocialSetMailFolder {
        mail_id: String,
        folder: MailFolder,
    },
    SocialDeleteMail(String),
    SetLanguage(UiLanguage),
    ToggleCloseToTray,
    ToggleStartWithWindows,
    ToggleLaunchCompanions,
    ToggleControllerNavigation,
    AddCompanionProgram(PathBuf),
    RemoveCompanionProgram(PathBuf),
    ToggleCompanionProgram(PathBuf),
    SaveCompanionArguments {
        path: PathBuf,
        arguments: String,
    },
    RestorePreviousLayout,
    UnlockVault,
    SaveGameSettingsBackup(usize),
    RestoreGameSettingsBackup {
        account_idx: usize,
        backup_id: String,
    },
    InstallDgVoodoo,
    OpenDgVoodooCpl,
    RemoveDgVoodoo,
    OpenDgVoodooFolder,
    SetDgVoodooConfig(Option<PathBuf>),
    CheckXIrisUpdate,
    InstallXIris,
    RemoveXIris,
    OpenXIrisFolder,
    InstallXIrisAddons,
    SetReShadePreset(PathBuf),
    ToggleReShade,
    SetWindowerPath(Option<String>),
    SetAshitaPath(Option<String>),
    RepairInstall(String),
    LookupMarketQuote {
        query: String,
        stack: bool,
    },
    ClearMarketSearch,
    ReadHostFriendRoster(String),
    CheckLauncherUpdate,
    DownloadLauncherUpdate,
    ApplyLauncherUpdate,
    SetAutoCheckUpdates(bool),
    SetAutoInstallUpdates(bool),
    OpenUpdatesFolder,
}

/// Read-only account view model consumed by any UI layer.
#[derive(Debug, Clone)]
pub struct AccountView {
    pub index: usize,
    pub id: String,
    pub display_name: String,
    pub raw_name: String,
    pub pol_id: String,
    pub checked: bool,
    pub selected: bool,
    pub is_private: bool,
    pub server_label: String,
    pub target: ServerTarget,
    pub install_id: String,
    pub hook: HookLayer,
    pub windower_profile: Option<String>,
    pub ashita_ini: Option<String>,
    pub portrait: Option<String>,
    pub eco: EcoMode,
    pub mute_in_background: bool,
    pub auto_login_slot: Option<u8>,
    pub pre_sign_in: Option<bool>,
    pub effective_pre_sign_in: bool,
    pub prevent_idle_priority: bool,
    pub block_unfocused_pad: bool,
    pub resolution: (u32, u32),
    pub window_mode: u32,
    pub window_pos: Option<(i32, i32)>,
    pub window_size: Option<(u32, u32)>,
    pub sound_enabled: bool,
    pub virtual_dwords: BTreeMap<String, u32>,
    pub pad_flags: [bool; 6],
    pub padsin: [i32; 32],
    pub playtime_secs: u64,
    pub sessions_count: u32,
    pub last_played: Option<String>,
    pub session_elapsed_label: Option<String>,
    pub session_started_clock: Option<String>,
    pub has_saved_credentials: bool,
    pub has_totp: bool,
    pub lamp: AccountLamp,
    pub status_text: String,
    pub pre_signing_in: bool,
    pub needs_otp: bool,
    pub telemetry: Telemetry,
}

/// Read-only snapshot of the entire launcher state — UIs are pure functions of `AppSnapshot`.
/// Summary of the most recent completed Retail Verify / Update / Repair job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastUpdateResult {
    pub install_name: String,
    pub succeeded: bool,
    pub summary: String,
    pub files_checked: usize,
    pub missing_count: usize,
    pub mismatch_count: usize,
    pub completed_at: String,
}

#[derive(Debug, Clone)]
pub struct AppSnapshot {
    pub settings: AppSettings,
    pub greeting: &'static str,
    pub clock: VanaClock,
    pub accounts: Vec<AccountView>,
    pub groups: Vec<AccountGroup>,
    pub installations: Vec<Installation>,
    pub selected_account: usize,
    pub picked_count: usize,
    pub picked_running_count: usize,
    pub running_count: usize,
    pub signing_in_count: usize,
    pub signed_in_count: usize,
    pub all_picked_running: bool,
    pub zero_gpu_count: usize,
    pub picked_names: String,
    pub picked_hook_label: &'static str,
    pub social: SocialSnapshot,
    pub news: Vec<NewsItem>,
    pub total_news_count: usize,
    pub news_filter: NewsFilter,
    pub news_is_live: bool,
    pub news_loading: bool,
    pub windower_detected: bool,
    pub windower_exe_available: bool,
    pub windower_linux_deps_ready: bool,
    pub windower_resolved_path: Option<String>,
    pub ashita_detected: bool,
    pub ashita_resolved_path: Option<String>,
    pub windower_profiles: Vec<String>,
    pub ashita_inis: Vec<String>,
    pub monitors: Vec<MonitorInfo>,
    pub linux_compositor: Option<LinuxCompositor>,
    pub system_health: SystemHealth,
    pub game_compat: Option<GameCompatReport>,
    pub pol_portrait_dir: Option<PathBuf>,
    pub pol_portrait_sheets: Vec<String>,
    pub hotkey_statuses: HashMap<HotkeyAction, BindingStatus>,
    pub install_versions: HashMap<String, (Option<String>, Option<String>)>,
    pub install_update_status: HashMap<String, InstallUpdateStatus>,
    pub picked_needs_update: bool,
    pub update_job: Option<UpdateJobProgress>,
    pub last_update_result: Option<LastUpdateResult>,
    pub installer_region: Region,
    pub installer_status: LocalInstallerStatus,
    pub install_job: Option<InstallJobProgress>,
    pub tool_install_job: Option<ToolInstallProgress>,
    pub crashed: Vec<CrashedAccountView>,
    pub backups: Vec<BackupRecord>,
    pub game_settings_backups: Vec<GameSettingsBackup>,
    pub vault_error: Option<String>,
    pub can_undo_layout: bool,
    pub dgvoodoo_installed: bool,
    pub dg_job: Option<DgVoodooProgress>,
    pub xiris_installed: bool,
    pub xiris_version: Option<String>,
    pub xiris_job: Option<DgVoodooProgress>,
    pub xiris_update: XIrisUpdateState,
    pub xiris_addons: XIrisAddonStatus,
    pub reshade_preset_staged: bool,
    pub discord_status: DiscordStatus,
    pub market_searching: bool,
    pub market_search: Option<Result<MarketSearchResult, String>>,
    pub release_update: ReleaseUpdateState,
    pub prereq_job: Option<PrereqJobProgress>,
    pub playonline_import_detected: bool,
    pub forest_detected: bool,
    pub logs: Vec<LogEntry>,
}

#[derive(Debug, Clone)]
struct LiveSession {
    lamp: AccountLamp,
    status_text: String,
    needs_otp: bool,
    parked: bool,
    signed_in: bool,
    pre_signing_in: bool,
    pending_start_after_signin: bool,
    bootstrapped_with_ashita: bool,
    host_wrapper: GraphicsWrapper,
    telemetry: Telemetry,
    started_at: Option<Instant>,
    started_clock: Option<String>,
    launch_started_at: Option<Instant>,
    launch_mode_tag: &'static str,
    logged_d3d_milestone: bool,
    shutdown_requested: bool,
    auto_relaunch_times: Vec<Instant>,
    pending_window_rect: Option<(i32, i32, u32, u32)>,
    reattach_port: Option<u16>,
    reattach_token: Option<String>,
    host_pid: u32,
    host_start_time: u64,
    reattached: bool,
    external_live: bool,
    /// PID of the external bootloader (`ServerTarget::ExternalBootloader`) hosting this
    /// session's game: the session ends when that process does (`bootloader::is_running`).
    external_pid: Option<u32>,
    last_pushed_focus: Option<Option<bool>>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct LiveSessionRecord {
    account_id: String,
    reattach_port: u16,
    #[serde(default)]
    token_hex: String,
    #[serde(default)]
    reattach_token: Option<String>,
    #[serde(default)]
    pid: u32,
    #[serde(default)]
    start_time: u64,
    #[serde(default)]
    bootstrapped_with_ashita: bool,
    #[serde(default)]
    host_wrapper: GraphicsWrapper,
    #[serde(default)]
    started_clock: Option<String>,
}

impl LiveSession {
    fn is_live_game(&self) -> bool {
        self.lamp == AccountLamp::Game || (self.lamp == AccountLamp::Working && !self.pre_signing_in)
    }
}

impl Default for LiveSession {
    fn default() -> Self {
        Self {
            lamp: AccountLamp::Ready,
            status_text: "Ready".into(),
            needs_otp: false,
            parked: false,
            signed_in: false,
            pre_signing_in: false,
            pending_start_after_signin: false,
            bootstrapped_with_ashita: false,
            host_wrapper: GraphicsWrapper::Native,
            telemetry: Telemetry::default(),
            started_at: None,
            started_clock: None,
            launch_started_at: None,
            launch_mode_tag: "cold",
            logged_d3d_milestone: false,
            shutdown_requested: false,
            auto_relaunch_times: Vec::new(),
            pending_window_rect: None,
            reattach_port: None,
            reattach_token: None,
            host_pid: 0,
            host_start_time: 0,
            reattached: false,
            external_live: false,
            external_pid: None,
            last_pushed_focus: None,
        }
    }
}

enum SocialWorkerResult {
    Connected {
        account_id: String,
        pol_id: String,
        endpoint_note: String,
        updated_at: String,
        store: PolSocialStore,
    },
    Failed {
        account_id: String,
        message: String,
    },
}

type SavedWindowRect = (String, Option<(i32, i32)>, Option<(u32, u32)>);

/// UI-agnostic Crystal V2 Engine.
///
/// Owns 100% of configuration, installations, accounts, host supervision, and logging.
/// Any UI layer can be completely replaced without modifying a single line of `crystal-core`.
pub struct Engine {
    data_dir: PathBuf,
    config: LauncherConfig,
    vault: CredentialVault,
    discovered: DiscoveredEnvironment,
    windower_profiles: Vec<String>,
    ashita_inis: Vec<String>,
    monitors: Vec<MonitorInfo>,
    linux_compositor: Option<LinuxCompositor>,
    system_health: SystemHealth,
    game_compat: Option<GameCompatReport>,
    pol_portrait_dir: Option<PathBuf>,
    pol_portrait_sheets: Vec<String>,
    install_versions: HashMap<String, (Option<String>, Option<String>)>,
    install_update_status: HashMap<String, InstallUpdateStatus>,
    update_status_tx: Sender<(String, InstallUpdateStatus)>,
    update_status_rx: Receiver<(String, InstallUpdateStatus)>,
    pending_launch_after_update: HashMap<String, Vec<usize>>,
    used_totp_codes: HashMap<(String, String), Instant>,
    deferred_totp_launches: Vec<(usize, Instant)>,
    pending_otp_resends: Vec<(String, Instant)>,
    pending_presigns: Vec<(usize, Instant)>,
    pending_wayland_arranges: Vec<(usize, Instant)>,
    last_wayland_remember_poll: Instant,
    last_compositor_focus_poll: Instant,
    last_external_window_poll: Instant,
    update_job: Option<UpdateJobProgress>,
    last_update_result: Option<LastUpdateResult>,
    update_tx: Sender<UpdateJobProgress>,
    update_rx: Receiver<UpdateJobProgress>,
    update_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    installer_region: Region,
    installer_status: LocalInstallerStatus,
    install_job: Option<InstallJobProgress>,
    install_tx: Sender<InstallJobProgress>,
    install_rx: Receiver<InstallJobProgress>,
    install_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    tool_install_job: Option<ToolInstallProgress>,
    tool_install_tx: Sender<ToolInstallProgress>,
    tool_install_rx: Receiver<ToolInstallProgress>,
    tool_install_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    backups: Vec<BackupRecord>,
    game_settings_backups: Vec<GameSettingsBackup>,
    config_load_error: Option<String>,
    layout_undo_saved: Vec<SavedWindowRect>,
    market_search_gen: u64,
    market_searching: bool,
    market_search: Option<Result<MarketSearchResult, String>>,
    market_tx: Sender<(u64, Result<MarketSearchResult, String>)>,
    market_rx: Receiver<(u64, Result<MarketSearchResult, String>)>,
    dg_job: Option<DgVoodooProgress>,
    dg_job_tx: Sender<DgVoodooProgress>,
    dg_job_rx: Receiver<DgVoodooProgress>,
    xiris_job: Option<DgVoodooProgress>,
    xiris_job_tx: Sender<(DgVoodooProgress, Option<String>)>,
    xiris_job_rx: Receiver<(DgVoodooProgress, Option<String>)>,
    xiris_update: XIrisUpdateState,
    xiris_update_tx: Sender<XIrisUpdateState>,
    xiris_update_rx: Receiver<XIrisUpdateState>,
    release_update: ReleaseUpdateState,
    release_tx: Sender<ReleaseUpdateState>,
    release_rx: Receiver<ReleaseUpdateState>,
    release_apply_tx: Sender<Result<(), String>>,
    release_apply_rx: Receiver<Result<(), String>>,
    restart_requested: bool,
    prereq_job: Option<PrereqJobProgress>,
    prereq_tx: Sender<PrereqJobProgress>,
    prereq_rx: Receiver<PrereqJobProgress>,
    prereq_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    discord_status: DiscordStatus,
    discord_worker: DiscordRpcWorker,
    discord_rx: Receiver<DiscordStatus>,
    pending_crash_relaunches: HashMap<String, Instant>,
    last_crash_countdown_tick: Instant,
    crashed: Vec<CrashedAccountView>,
    selected_account: usize,
    last_focused_running: usize,
    sessions: HashMap<String, LiveSession>,
    social_state: PolSocialState,
    social_account_id: Option<String>,
    social_store: PolSocialStore,
    social_tx: Sender<SocialWorkerResult>,
    social_rx: Receiver<SocialWorkerResult>,
    news: Vec<NewsItem>,
    news_filter: NewsFilter,
    news_is_live: bool,
    news_loading: bool,
    news_tx: Sender<Vec<NewsItem>>,
    news_rx: Receiver<Vec<NewsItem>>,
    hotkeys: HotkeyManager,
    hotkey_rx: Receiver<FiredHotkey>,
    logs: LogRing,
    supervisor: Supervisor,
    evt_rx: Receiver<SessionEvent>,
    cached_windower_exe_available: bool,
    cached_windower_linux_deps_ready: bool,
    cached_dgvoodoo_installed: bool,
    cached_xiris_installed: bool,
    cached_xiris_version: Option<String>,
    cached_xiris_addons: XIrisAddonStatus,
    cached_reshade_preset_staged: bool,
    cached_playonline_import_detected: bool,
    cached_forest_detected: bool,
    cached_install_exists: HashMap<String, bool>,
    cached_install_has_patch_ver: HashMap<String, bool>,
    pending_layout_save_due: Option<Instant>,
}

impl Engine {
    pub fn default_data_dir() -> PathBuf {
        LauncherConfig::default_data_dir()
    }

    pub fn new(data_dir: PathBuf, host_exe: PathBuf) -> Self {
        let logs = LogRing::with_file(4096, data_dir.join("crystal.log"));
        logs.info(
            "engine",
            format!(
                "Crystal Launcher v{} started (data_dir={})",
                env!("CARGO_PKG_VERSION"),
                data_dir.display()
            ),
        );

        let config_path = data_dir.join("crystal.toml");
        let had_existing_config = config_path.is_file();
        let mut config_load_error = None;
        let mut config = match LauncherConfig::load_or_default(&data_dir) {
            Ok(cfg) => cfg,
            Err(err) => {
                let msg = format!("Could not read crystal.toml ({err}); preserving file on disk");
                logs.error("config", &msg);
                config_load_error = Some(msg);
                LauncherConfig::default()
            }
        };

        let mut vault = match CredentialVault::load_or_default(&data_dir) {
            Ok(v) => v,
            Err(VaultError::Keyring(msg)) => {
                logs.warn("vault", format!("Keyring locked or unavailable: {msg}"));
                let mut v = CredentialVault::default();
                v.access_error = Some(msg);
                v
            }
            Err(err) => {
                let msg = format!("Could not open vault.bin ({err}); unlock or fix before saving");
                logs.error("vault", &msg);
                let mut v = CredentialVault::default();
                v.access_error = Some(msg);
                v
            }
        };

        // First-boot upgrade from Crystal Launcher 1.2.x (read-only: never modifies 1.2.x files).
        let mut migrated_from_v1 = false;
        let mut v1_preferred_wrapper: Option<GraphicsWrapper> = None;
        if !had_existing_config && config_load_error.is_none() {
            #[cfg(windows)]
            let v1_dir = crystal_v1_data_dir_in(&data_dir).or_else(|| {
                (data_dir == LauncherConfig::default_data_dir())
                    .then(crystal_v1_data_dir)
                    .flatten()
            });
            #[cfg(not(windows))]
            let v1_dir = crystal_v1_data_dir_in(&data_dir);
            if let Some(v1_dir) = v1_dir {
                match import_from_crystal_v1(&v1_dir) {
                    Ok(bundle) => {
                        migrated_from_v1 = true;
                        v1_preferred_wrapper = bundle.settings.preferred_wrapper;
                        let summary = apply_bundle_to_state(&mut config, &mut vault, bundle);
                        if let Some(v1_root) = crystal_v1_root_dir(&v1_dir)
                            && graphics::migrate_v1_dgvoodoo_and_reshade(
                                &v1_root,
                                &data_dir,
                                &host_exe,
                                config.settings.reshade_enabled,
                            )
                        {
                            logs.info(
                                "graphics",
                                format!(
                                    "Migrated Crystal Launcher 1.2.x dgVoodoo2/ReShade files from {}",
                                    v1_root.display()
                                ),
                            );
                        }
                        if summary.enable_start_with_windows {
                            let _ = windows_desktop::set_start_with_windows(true);
                        }
                        if let Err(err) = config.save(&data_dir) {
                            logs.error("import", format!("Failed to save migrated crystal.toml: {err}"));
                        }
                        if let Err(err) = vault.save(&data_dir) {
                            logs.error("vault", format!("Failed to save migrated vault: {err}"));
                        }
                        logs.info(
                            "import",
                            format!(
                                "Migrated Crystal Launcher 1.2.x from {} ({} account(s), {} group(s), {} TOTP, settings & layouts preserved)",
                                v1_dir.display(),
                                summary.added + summary.updated,
                                summary.groups_added,
                                summary.totp_count
                            ),
                        );
                    }
                    Err(err) => {
                        logs.warn(
                            "import",
                            format!(
                                "Detected Crystal Launcher 1.2.x data at {} but could not migrate automatically: {err}",
                                v1_dir.display()
                            ),
                        );
                    }
                }
            } else {
                #[cfg(windows)]
                if data_dir == LauncherConfig::default_data_dir()
                    && let Ok(local) = std::env::var("LOCALAPPDATA")
                {
                    let alpha_dir = PathBuf::from(local).join("Crystal Launcher V2");
                    if alpha_dir.join("crystal.toml").is_file()
                        && let Ok(alpha_cfg) = LauncherConfig::load_or_default(&alpha_dir)
                    {
                        config = alpha_cfg;
                        let _ = config.save(&data_dir);
                        if !data_dir.join("vault.bin").is_file()
                            && alpha_dir.join("vault.bin").is_file()
                            && let Ok(alpha_vault) = CredentialVault::load_or_default(&alpha_dir)
                        {
                            vault = alpha_vault;
                            let _ = vault.save(&data_dir);
                        }
                        logs.info(
                            "import",
                            format!(
                                "Carried over previous pre-release settings from {}",
                                alpha_dir.display()
                            ),
                        );
                    }
                }
            }
        }

        config.settings.language.activate();
        config.settings.start_with_windows = windows_desktop::starts_with_windows();
        let initial_prefix_hints: Vec<PathBuf> = config
            .settings
            .install_prefix_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .into_iter()
            .collect();
        let discovered = discover_environment_with_hints(&initial_prefix_hints);
        let mut added_on_boot = 0usize;
        if !discovered.installations.is_empty() {
            logs.info(
                "discovery",
                format!(
                    "Detected {} local FFXI installation(s) (Windower={}, Ashita={})",
                    discovered.installations.len(),
                    discovered.windower_hook_dll.is_some(),
                    discovered.ashita_dll.is_some()
                ),
            );
            for inst in &discovered.installations {
                if !config
                    .installations
                    .iter()
                    .any(|e| e.ffxi_dir.eq_ignore_ascii_case(&inst.ffxi_dir))
                {
                    config.installations.insert(0, inst.clone());
                    added_on_boot += 1;
                }
            }
        }
        let mut applied_v1_wrapper = false;
        if let Some(pref) = v1_preferred_wrapper {
            for inst in &mut config.installations {
                if !inst.patch_locked && inst.wrapper != pref {
                    inst.wrapper = pref;
                    applied_v1_wrapper = true;
                }
            }
        }
        let rebound_on_boot = rebind_placeholder_retail_accounts(&mut config, &logs);

        // Automatically heal any saved retail installation whose `pol_dir` does not contain `polcore.dll`
        let mut repaired_pol = added_on_boot > 0 || rebound_on_boot > 0 || applied_v1_wrapper;
        for inst in &mut config.installations {
            if !inst.patch_locked && !has_polcore_dll(&inst.pol_dir)
                && let Some(real_pol) = probe_pol_dir(inst.region, Some(&inst.ffxi_dir)) {
                    logs.info(
                        "discovery",
                        format!(
                            "Resolved PlayOnlineViewer path for '{}' -> {}",
                            inst.name, real_pol
                        ),
                    );
                    inst.pol_dir = real_pol;
                    repaired_pol = true;
                }
        }
        if repaired_pol && config_load_error.is_none() {
            let _ = config.save(&data_dir);
        }

        // On Windows, `DxvkD3d8` is a Linux-only Wine wrapper (no-op on Windows). Automatically
        // heal any earlier 1.3.0 `crystal.toml` (recovering 1.2.x cached dgVoodoo2/ReShade files,
        // upgrading `DxvkD3d8` -> `DgVoodoo2` unless 1.2.x explicitly disabled dgVoodoo, and
        // restoring `cv1-*` accounts forced into `ZeroGpu` back to `Full`) so testers never have
        // to delete config files.
        #[cfg(target_os = "windows")]
        let auto_install_dgvoodoo = {
            let v1_dir = crystal_v1_data_dir_in(&data_dir).or_else(|| {
                (data_dir == LauncherConfig::default_data_dir())
                    .then(crystal_v1_data_dir)
                    .flatten()
            });
            let (healed, should_auto_install) = heal_windows_legacy_dxvk_config(
                &mut config,
                &data_dir,
                &host_exe,
                v1_dir.as_deref(),
                &logs,
            );
            if healed && config_load_error.is_none() {
                let _ = config.save(&data_dir);
            }
            should_auto_install
        };
        #[cfg(not(target_os = "windows"))]
        let auto_install_dgvoodoo = false;

        let (supervisor, evt_rx) = Supervisor::new(host_exe, logs.clone());
        let (news_tx, news_rx) = mpsc::channel();
        let windower_profiles = discover_windower_profiles(
            config.settings.windower_path.as_deref(),
            discovered.windower_hook_dll.as_deref(),
        );
        let ashita_inis = discover_ashita_inis(
            config.settings.ashita_path.as_deref(),
            discovered.ashita_dll.as_deref(),
        );
        let pruned = prune_old_logs(&data_dir, 14);
        if pruned > 0 {
            logs.info("logs", format!("Cleaned up {pruned} log archive(s) older than 14 days"));
        }
        let linux_compositor = detect_linux_compositor();
        let monitors = discover_monitors();
        if let Some(comp) = linux_compositor {
            logs.info(
                "display",
                format!(
                    "Detected {} desktop ({} monitor(s))",
                    comp.label(),
                    monitors.len()
                ),
            );
        }
        let system_health = probe_system_health();
        let boot_pref_install = config.accounts.first().map(|a| a.install_id.as_str());
        let game_compat = probe_game_compat_for_install(&config.installations, boot_pref_install);
        let pol_dirs: Vec<&str> = config
            .installations
            .iter()
            .map(|i| i.pol_dir.as_str())
            .collect();
        let pol_portrait_dir = discover_pol_portrait_dir(&pol_dirs);
        let pol_portrait_sheets = pol_portrait_dir
            .as_deref()
            .map(list_pol_portrait_sheets)
            .unwrap_or_default();
        let install_versions = probe_install_versions(&config.installations);
        let (update_tx, update_rx) = mpsc::channel();
        let (update_status_tx, update_status_rx) = mpsc::channel();
        let installer_region = config
            .installations
            .iter()
            .find(|i| !i.patch_locked)
            .map(|i| i.region)
            .unwrap_or(Region::Us);
        let installer_status = probe_local_installer(
            installer_region,
            config.settings.installer_dir.as_deref(),
            config.settings.install_prefix_dir.as_deref(),
        );
        let (install_tx, install_rx) = mpsc::channel();
        let (tool_install_tx, tool_install_rx) = mpsc::channel();
        let (social_tx, social_rx) = mpsc::channel();
        let backups = list_backups(&data_dir);
        let (hotkeys, hotkey_rx) =
            HotkeyManager::new(config.settings.global_hotkeys, &config.settings.hotkeys);
        let default_social_acc = config
            .accounts
            .iter()
            .find(|a| !a.target.is_private())
            .or_else(|| config.accounts.first())
            .map(|a| a.id.clone());

        let (market_tx, market_rx) = mpsc::channel();
        let (dg_job_tx, dg_job_rx) = mpsc::channel();
        let (xiris_job_tx, xiris_job_rx) = mpsc::channel();
        let (xiris_update_tx, xiris_update_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (release_apply_tx, release_apply_rx) = mpsc::channel();
        let (prereq_tx, prereq_rx) = mpsc::channel();
        let (discord_tx, discord_rx) = mpsc::channel();
        let discord_worker = DiscordRpcWorker::spawn(DEFAULT_DISCORD_APP_ID, discord_tx, logs.clone());
        let initial_discord_status = if config.settings.discord_rpc {
            DiscordStatus::Waiting
        } else {
            DiscordStatus::Disabled
        };
        release::clean_stale_apply_helpers(&release::updates_dir(&data_dir));
        let game_settings_backups = game_settings::list_backups(&data_dir);
        let mut engine = Self {
            data_dir,
            config,
            vault,
            discovered,
            windower_profiles,
            ashita_inis,
            monitors,
            linux_compositor,
            system_health,
            game_compat,
            pol_portrait_dir,
            pol_portrait_sheets,
            install_versions,
            install_update_status: HashMap::new(),
            update_status_tx,
            update_status_rx,
            pending_launch_after_update: HashMap::new(),
            used_totp_codes: HashMap::new(),
            deferred_totp_launches: Vec::new(),
            pending_otp_resends: Vec::new(),
            pending_presigns: Vec::new(),
            pending_wayland_arranges: Vec::new(),
            last_wayland_remember_poll: Instant::now(),
            last_compositor_focus_poll: Instant::now(),
            last_external_window_poll: Instant::now(),
            update_job: None,
            last_update_result: None,
            update_tx,
            update_rx,
            update_cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            installer_region,
            installer_status,
            install_job: None,
            install_tx,
            install_rx,
            install_cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            tool_install_job: None,
            tool_install_tx,
            tool_install_rx,
            tool_install_cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            backups,
            game_settings_backups,
            config_load_error,
            layout_undo_saved: Vec::new(),
            market_search_gen: 0,
            market_searching: false,
            market_search: None,
            market_tx,
            market_rx,
            dg_job: None,
            dg_job_tx,
            dg_job_rx,
            xiris_job: None,
            xiris_job_tx,
            xiris_job_rx,
            xiris_update: XIrisUpdateState::Idle,
            xiris_update_tx,
            xiris_update_rx,
            release_update: ReleaseUpdateState::Idle,
            release_tx,
            release_rx,
            release_apply_tx,
            release_apply_rx,
            restart_requested: false,
            prereq_job: None,
            prereq_tx,
            prereq_rx,
            prereq_cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            discord_status: initial_discord_status,
            discord_worker,
            discord_rx,
            pending_crash_relaunches: HashMap::new(),
            last_crash_countdown_tick: Instant::now(),
            crashed: Vec::new(),
            selected_account: 0,
            last_focused_running: 0,
            sessions: HashMap::new(),
            social_state: PolSocialState::SignedOut,
            social_account_id: default_social_acc,
            social_store: PolSocialStore::default(),
            social_tx,
            social_rx,
            news: fallback_news(),
            news_filter: NewsFilter::All,
            news_is_live: false,
            news_loading: false,
            news_tx,
            news_rx,
            hotkeys,
            hotkey_rx,
            logs,
            supervisor,
            evt_rx,
            cached_windower_exe_available: false,
            cached_windower_linux_deps_ready: false,
            cached_dgvoodoo_installed: false,
            cached_xiris_installed: false,
            cached_xiris_version: None,
            cached_xiris_addons: XIrisAddonStatus::default(),
            cached_reshade_preset_staged: false,
            cached_playonline_import_detected: false,
            cached_forest_detected: false,
            cached_install_exists: HashMap::new(),
            cached_install_has_patch_ver: HashMap::new(),
            pending_layout_save_due: None,
        };
        engine.refresh_fs_probe_cache();
        engine.reattach_live_sessions();
        engine.spawn_news_fetch();
        if engine.config.settings.warm_standby {
            engine.spawn_startup_prefetch_all();
        }
        engine.spawn_retail_update_checks();
        let _ = (migrated_from_v1, auto_install_dgvoodoo);
        engine.maybe_auto_install_dgvoodoo();
        #[cfg(not(test))]
        if engine.config.settings.auto_check_updates {
            engine.dispatch(EngineAction::CheckLauncherUpdate);
            if engine.cached_xiris_installed {
                engine.dispatch(EngineAction::CheckXIrisUpdate);
            }
        }
        #[cfg(not(test))]
        if engine.config.settings.discord_rpc {
            engine.sync_discord_presence();
        }
        engine
    }

    /// True after a signed self-update helper has been spawned and the launcher should exit
    /// so the helper can swap files and relaunch without touching running FFXI processes.
    pub fn restart_requested(&self) -> bool {
        self.restart_requested
    }

    /// True while global controller hotkeys are enabled and at least one controller chord is bound.
    pub fn has_active_pad_hotkeys(&self) -> bool {
        self.hotkeys.has_active_pad_watcher()
    }

    /// Zero-allocation count of currently live game sessions (matches `AppSnapshot::running_count`).
    pub fn running_count(&self) -> usize {
        self.config
            .accounts
            .iter()
            .filter(|acc| {
                self.sessions
                    .get(&acc.id)
                    .is_some_and(LiveSession::is_live_game)
            })
            .count()
    }

    /// Zero-allocation check for whether any account session is currently `AccountLamp::Working`.
    pub fn any_working(&self) -> bool {
        self.config.accounts.iter().any(|acc| {
            self.sessions
                .get(&acc.id)
                .is_some_and(|s| s.lamp == AccountLamp::Working)
        })
    }

    /// Zero-allocation check for whether controller UI navigation is enabled.
    pub fn controller_navigation_enabled(&self) -> bool {
        self.config.settings.controller_navigation
    }

    /// Drain all asynchronous events pushed by running 32-bit `pol.exe` hosts and background workers.
    /// Returns `true` if any state changed and the UI should re-render.
    pub fn poll_events(&mut self) -> bool {
        self.poll_events_with_visibility(true)
    }

    /// Drain all asynchronous events pushed by running 32-bit `pol.exe` hosts and background workers.
    /// When `ui_visible` is `false` (unfocused, minimized, or hidden in tray), routine 1 Hz FPS
    /// telemetry ticks update internal session state without flagging a UI redraw.
    pub fn poll_events_with_visibility(&mut self, ui_visible: bool) -> bool {
        let mut changed = false;
        while let Ok(hk) = self.hotkey_rx.try_recv() {
            self.handle_hotkey(hk);
            changed = true;
        }
        while let Ok(items) = self.news_rx.try_recv() {
            self.news_loading = false;
            if !items.is_empty() {
                self.news = items;
                self.news_is_live = true;
            }
            changed = true;
        }
        while let Ok((seq, res)) = self.market_rx.try_recv() {
            if seq == self.market_search_gen {
                self.market_searching = false;
                self.market_search = Some(res);
                changed = true;
            }
        }
        while let Ok(status) = self.discord_rx.try_recv() {
            let next = if self.config.settings.discord_rpc {
                status
            } else {
                DiscordStatus::Disabled
            };
            if self.discord_status != next {
                self.discord_status = next;
                changed = true;
            }
        }
        while let Ok(prog) = self.dg_job_rx.try_recv() {
            if !prog.active {
                if let Some(ref err) = prog.error {
                    self.logs.error("graphics", err.clone());
                } else {
                    self.logs.info("graphics", prog.step.clone());
                }
                self.refresh_fs_probe_cache();
            }
            self.dg_job = if prog.active || prog.error.is_some() {
                Some(prog)
            } else {
                None
            };
            changed = true;
        }
        while let Ok((prog, installed_ver)) = self.xiris_job_rx.try_recv() {
            if !prog.active {
                if let Some(ref err) = prog.error {
                    self.logs.error("graphics", err.clone());
                } else {
                    self.logs.info("graphics", prog.step.clone());
                    if let Some(version) = installed_ver {
                        self.xiris_update = XIrisUpdateState::UpToDate { version };
                    }
                }
                self.refresh_fs_probe_cache();
            }
            self.xiris_job = if prog.active || prog.error.is_some() {
                Some(prog)
            } else {
                None
            };
            changed = true;
        }
        while let Ok(state) = self.xiris_update_rx.try_recv() {
            match &state {
                XIrisUpdateState::Available(rel) => self.logs.info(
                    "graphics",
                    format!("XIris {} is available on GitHub ({})", rel.tag, rel.asset_name),
                ),
                XIrisUpdateState::Failed(err) => {
                    self.logs.warn("graphics", format!("XIris update check failed: {err}"));
                }
                _ => {}
            }
            self.xiris_update = state;
            changed = true;
        }
        let mut auto_download_release = false;
        while let Ok(state) = self.release_rx.try_recv() {
            match &state {
                ReleaseUpdateState::Available(rel) => {
                    self.logs.info(
                        "release",
                        format!("Crystal Launcher v{} is available", rel.version),
                    );
                    if self.config.settings.auto_install_updates {
                        auto_download_release = true;
                    }
                }
                ReleaseUpdateState::Downloaded { version, path, .. } => self.logs.info(
                    "release",
                    format!(
                        "Verified Crystal Launcher v{version} saved to {}",
                        path.display()
                    ),
                ),
                ReleaseUpdateState::Failed(err) => self.logs.warn("release", err),
                _ => {}
            }
            self.release_update = state;
            changed = true;
        }
        if auto_download_release {
            self.dispatch(EngineAction::DownloadLauncherUpdate);
        }
        while let Ok(res) = self.release_apply_rx.try_recv() {
            match res {
                Ok(()) => {
                    self.logs.info(
                        "release",
                        "Self-update helper launched — restarting Crystal Launcher into the new version",
                    );
                    self.restart_requested = true;
                }
                Err(err) => {
                    self.logs.warn("release", &err);
                    self.release_update = ReleaseUpdateState::Failed(err);
                }
            }
            changed = true;
        }
        while let Ok(prog) = self.prereq_rx.try_recv() {
            let finished = !prog.active;
            if finished {
                if let Some(ref err) = prog.error {
                    self.logs.warn(
                        "system",
                        format!("{} install did not finish: {err}", prog.component.title()),
                    );
                } else if prog.restart_required {
                    self.logs.info(
                        "system",
                        format!(
                            "{} installed (Windows restart required to finish)",
                            prog.component.title()
                        ),
                    );
                } else {
                    self.logs.info(
                        "system",
                        format!("{} setup finished", prog.component.title()),
                    );
                }
                self.system_health = probe_system_health();
            }
            self.prereq_job = Some(prog);
            changed = true;
        }
        let mut settled_installs: Vec<(String, bool)> = Vec::new();
        while let Ok((inst_id, status)) = self.update_status_rx.try_recv() {
            let mut is_up_to_date = false;
            let mut allow_local_park = false;
            match &status {
                InstallUpdateStatus::UpToDate { pol_ver, ffxi_ver } => {
                    is_up_to_date = true;
                    allow_local_park = true;
                    self.logs.info(
                        "updater",
                        format!("'{inst_id}' up to date (POL {pol_ver} · FFXI {ffxi_ver})"),
                    );
                }
                InstallUpdateStatus::UpdateAvailable {
                    pol_local,
                    pol_server,
                    pol_needs_update,
                    ffxi_local,
                    ffxi_server,
                    ffxi_needs_update,
                } => {
                    self.logs.warn(
                        "updater",
                        format!(
                            "Update available for '{inst_id}': POL {} -> {} (need={pol_needs_update}), FFXI {} -> {} (need={ffxi_needs_update})",
                            pol_local.as_deref().unwrap_or("unpatched"),
                            pol_server,
                            ffxi_local.as_deref().unwrap_or("unpatched"),
                            ffxi_server,
                        ),
                    );
                }
                InstallUpdateStatus::Error(err) => {
                    allow_local_park = true;
                    self.logs
                        .warn("updater", format!("Update check failed for '{inst_id}': {err}"));
                }
                _ => {}
            }
            if allow_local_park {
                settled_installs.push((inst_id.clone(), is_up_to_date));
            }
            self.install_update_status.insert(inst_id, status);
            self.install_versions = probe_install_versions(&self.config.installations);
            self.refresh_fs_probe_cache();
            changed = true;
        }
        if !self.update_job.as_ref().is_some_and(|j| j.active) {
            for (inst_id, is_up_to_date) in settled_installs {
                if self.has_any_auto_presign_for_install(&inst_id) && is_up_to_date {
                    self.queue_auto_presign_for_install(&inst_id);
                } else if self.config.settings.warm_standby {
                    self.maybe_park_warm_standby_for_install(&inst_id);
                }
            }
        }
        let mut launch_after_update: Vec<usize> = Vec::new();
        while let Ok(prog) = self.update_rx.try_recv() {
            if let Some(ref summary) = prog.summary {
                if prog.succeeded {
                    self.logs
                        .info("updater", format!("{}: {summary}", prog.install_name));
                } else {
                    self.logs
                        .warn("updater", format!("{}: {summary}", prog.install_name));
                }
            }
            if !prog.active {
                self.install_versions = probe_install_versions(&self.config.installations);
                self.game_compat = probe_game_compat_for_install(
                    &self.config.installations,
                    self.selected_install_id(),
                );
                self.refresh_fs_probe_cache();
                let summary_text = prog
                    .summary
                    .clone()
                    .unwrap_or_else(|| prog.step.clone());
                self.last_update_result = Some(LastUpdateResult {
                    install_name: prog.install_name.clone(),
                    succeeded: prog.succeeded,
                    summary: summary_text,
                    files_checked: prog.checked.max(prog.total),
                    missing_count: prog.missing_count,
                    mismatch_count: prog.mismatch_count,
                    completed_at: chrono::Local::now().format("%H:%M").to_string(),
                });
                if let Some(queued) = self.pending_launch_after_update.remove(&prog.install_id) {
                    self.reset_updating_sessions(&queued);
                    if prog.succeeded {
                        for idx in queued {
                            if !launch_after_update.contains(&idx) {
                                launch_after_update.push(idx);
                            }
                        }
                    }
                }
            }
            self.update_job = Some(prog);
            changed = true;
        }
        for idx in launch_after_update {
            self.launch_index(idx);
            changed = true;
        }
        let mut should_rescan_installs = false;
        let mut install_job_finished = false;
        while let Ok(prog) = self.install_rx.try_recv() {
            if !prog.active {
                install_job_finished = true;
                self.refresh_installer_status();
                match prog.stage {
                    InstallStage::Completed => {
                        self.logs
                            .info("installer", format!("{}: {}", prog.step, prog.detail));
                    }
                    InstallStage::Cancelled => {
                        self.logs.info("installer", prog.detail.clone());
                    }
                    InstallStage::Error => {
                        self.logs
                            .error("installer", format!("{}: {}", prog.step, prog.detail));
                    }
                    _ => {}
                }
                if prog.rescan_installs {
                    should_rescan_installs = true;
                }
            }
            self.install_job = Some(prog);
            changed = true;
        }
        if should_rescan_installs {
            self.dispatch(EngineAction::DiscoverInstalls);
        } else if install_job_finished {
            self.refresh_fs_probe_cache();
        }
        let mut ashita_installed_dll: Option<PathBuf> = None;
        let mut windower_installed_dll: Option<PathBuf> = None;
        let mut should_rescan_tools = false;
        let mut tool_job_finished = false;
        while let Ok(prog) = self.tool_install_rx.try_recv() {
            if !prog.active {
                tool_job_finished = true;
                if prog.succeeded {
                    self.logs.info(
                        "tools",
                        format!("{}: {} ({})", prog.tool_name, prog.step, prog.detail),
                    );
                    if let Some(ref dll) = prog.installed_dll {
                        if prog.tool_name == "Windower 4" {
                            windower_installed_dll = Some(dll.clone());
                        } else {
                            ashita_installed_dll = Some(dll.clone());
                        }
                    }
                } else {
                    self.logs.warn(
                        "tools",
                        format!("{}: {} ({})", prog.tool_name, prog.step, prog.detail),
                    );
                }
                if prog.rescan_tools {
                    should_rescan_tools = true;
                }
            }
            self.tool_install_job = Some(prog);
            changed = true;
        }
        if let Some(dll) = ashita_installed_dll {
            self.config.settings.ashita_path = Some(dll.to_string_lossy().into_owned());
            self.save_config();
            should_rescan_tools = true;
        }
        if let Some(dll) = windower_installed_dll {
            self.config.settings.windower_path = Some(dll.to_string_lossy().into_owned());
            self.save_config();
            should_rescan_tools = true;
        }
        if should_rescan_tools {
            self.dispatch(EngineAction::DiscoverInstalls);
        } else if tool_job_finished {
            self.refresh_fs_probe_cache();
        }
        while let Ok(res) = self.social_rx.try_recv() {
            match res {
                SocialWorkerResult::Connected {
                    account_id,
                    pol_id,
                    endpoint_note,
                    updated_at,
                    mut store,
                } => {
                    store.recompute_friend_unreads();
                    self.social_account_id = Some(account_id.clone());
                    self.social_store = store;
                    let running = self.is_account_running(&account_id);
                    self.social_state = if running {
                        PolSocialState::InGameSuspended {
                            account_id: account_id.clone(),
                            pol_id,
                            updated_at,
                        }
                    } else {
                        PolSocialState::SignedIn {
                            account_id: account_id.clone(),
                            pol_id,
                            updated_at,
                            endpoint_note: endpoint_note.clone(),
                        }
                    };
                    self.logs.info(
                        "pol",
                        format!("PlayOnline social ready for '{account_id}' ({endpoint_note})"),
                    );
                }
                SocialWorkerResult::Failed { account_id, message } => {
                    self.social_state = PolSocialState::Error {
                        account_id: account_id.clone(),
                        message: message.clone(),
                    };
                    self.logs
                        .warn("pol", format!("PlayOnline sign-in failed for '{account_id}': {message}"));
                }
            }
            changed = true;
        }
        let mut auto_start_after_signin_ids: Vec<String> = Vec::new();
        let mut auto_roster_ids: Vec<String> = Vec::new();
        let mut live_sessions_dirty = false;
        let mut discord_presence_dirty = false;
        while let Ok(SessionEvent { account_id, event }) = self.evt_rx.try_recv() {
            let acc_label = self
                .config
                .accounts
                .iter()
                .find(|a| a.id == account_id)
                .map(|a| a.name.clone())
                .unwrap_or_else(|| account_id.clone());
            let session = self.sessions.entry(account_id.clone()).or_default();
            match event {
                HostEvent::Hello {
                    supports_friend_roster: _,
                    pid,
                    wine_version,
                    reattach_port,
                    reattach_token,
                    start_time,
                } => {
                    changed = true;
                    session.shutdown_requested = false;
                    session.external_live = false;
                    session.host_pid = pid;
                    if start_time > 0 {
                        session.host_start_time = start_time;
                    }
                    if reattach_token.is_some() {
                        session.reattach_token = reattach_token;
                    }
                    if reattach_port.is_some() {
                        session.reattach_port = reattach_port;
                        if session.is_live_game() {
                            live_sessions_dirty = true;
                        }
                    }
                    if !session.parked && session.lamp != AccountLamp::Game {
                        session.lamp = AccountLamp::Working;
                        session.status_text = match wine_version {
                            Some(w) => format!("Wine {w} (pid {pid})"),
                            None => "Connected".into(),
                        };
                    }
                }
                HostEvent::Stage(stage) => {
                    changed = true;
                    session.needs_otp = false;
                    match stage {
                        RuntimeStage::Parked => {
                            if session.reattached {
                                self.logs.warn(
                                    format!("host::{account_id}"),
                                    "Ignored Parked transition on reattached session",
                                );
                            } else {
                                session.parked = true;
                                session.signed_in = false;
                                session.pre_signing_in = false;
                                session.pending_start_after_signin = false;
                                session.external_live = false;
                                session.lamp = AccountLamp::Ready;
                                session.status_text = "Ready".into();
                            }
                        }
                        RuntimeStage::SignedIn => {
                            live_sessions_dirty = true;
                            if let Some(t0) = session.launch_started_at.take() {
                                self.logs.info(
                                    "timing",
                                    format!(
                                        "'{acc_label}' pre-sign-in ready in {:.2}s (instant play armed)",
                                        t0.elapsed().as_secs_f64()
                                    ),
                                );
                            }
                            session.logged_d3d_milestone = false;
                            // Record playtime when returning from an FFXI session (Keep Signed In).
                            let elapsed = session
                                .started_at
                                .take()
                                .map(|t| t.elapsed().as_secs())
                                .unwrap_or(0);
                            session.started_clock = None;
                            session.telemetry = Telemetry::default();
                            session.parked = false;
                            session.signed_in = true;
                            session.pre_signing_in = false;
                            session.external_live = false;
                            session.shutdown_requested = false;
                            session.lamp = AccountLamp::SignedIn;
                            session.status_text = stage.label();
                            self.crashed.retain(|c| c.account_id != account_id);

                            if session.pending_start_after_signin {
                                session.pending_start_after_signin = false;
                                auto_start_after_signin_ids.push(account_id.clone());
                            } else {
                                auto_roster_ids.push(account_id.clone());
                            }

                            if elapsed > 0 {
                                record_account_playtime(
                                    &mut self.config,
                                    &self.data_dir,
                                    &account_id,
                                    elapsed,
                                );
                            }
                        }
                        RuntimeStage::InGame { .. } => {
                            live_sessions_dirty = true;
                            discord_presence_dirty = true;
                            if let Some(t0) = session.launch_started_at.take() {
                                self.logs.info(
                                    "timing",
                                    format!(
                                        "'{acc_label}' in game in {:.2}s end-to-end (mode={})",
                                        t0.elapsed().as_secs_f64(),
                                        session.launch_mode_tag
                                    ),
                                );
                            }
                            session.parked = false;
                            session.signed_in = false;
                            session.pre_signing_in = false;
                            session.pending_start_after_signin = false;
                            session.external_live = false;
                            session.last_pushed_focus = None;
                            session.status_text = stage.label();
                            session.lamp = AccountLamp::Game;
                            if session.started_at.is_none() {
                                session.started_at = Some(Instant::now());
                                session.started_clock =
                                    Some(chrono::Local::now().format("%H:%M").to_string());
                            }
                            self.crashed.retain(|c| c.account_id != account_id);
                        }
                        RuntimeStage::Exited { code } => {
                            live_sessions_dirty = true;
                            discord_presence_dirty = true;
                            session.launch_started_at = None;
                            session.logged_d3d_milestone = false;
                            session.bootstrapped_with_ashita = false;
                            session.pre_signing_in = false;
                            session.pending_start_after_signin = false;
                            session.reattach_port = None;
                            session.reattach_token = None;
                            session.host_pid = 0;
                            session.host_start_time = 0;
                            session.reattached = false;
                            session.external_live = false;
                            session.last_pushed_focus = None;
                            let elapsed = session
                                .started_at
                                .take()
                                .map(|t| t.elapsed().as_secs())
                                .unwrap_or(0);
                            session.started_clock = None;
                            session.telemetry = Telemetry::default();
                            let was_shutdown = session.shutdown_requested;
                            let was_idle_host = session.parked || session.signed_in;
                            session.shutdown_requested = false;
                            session.parked = false;
                            session.signed_in = false;

                            // Reopen PlayOnline Friends messaging once this account's FFXI process exits.
                            if let PolSocialState::InGameSuspended {
                                account_id: ref sid,
                                ref pol_id,
                                ..
                            } = self.social_state
                                && sid == &account_id
                            {
                                self.social_state = PolSocialState::SignedIn {
                                    account_id: sid.clone(),
                                    pol_id: pol_id.clone(),
                                    updated_at: chrono::Local::now().format("%H:%M:%S").to_string(),
                                    endpoint_note: "Reopened after FFXI exit".into(),
                                };
                            }

                            if elapsed > 0 {
                                record_account_playtime(
                                    &mut self.config,
                                    &self.data_dir,
                                    &account_id,
                                    elapsed,
                                );
                            }

                            if code == 0 || was_shutdown || was_idle_host {
                                session.status_text = "Ready".into();
                                session.lamp = AccountLamp::Ready;
                            } else {
                                if session.lamp != AccountLamp::Error
                                    || session.status_text.is_empty()
                                {
                                    session.status_text = format!("Exited ({code})");
                                }
                                session.lamp = AccountLamp::Error;
                                let reason = session.status_text.clone();
                                let mut scheduled_relaunch = false;
                                if self.config.settings.auto_relaunch_crashes {
                                    let now = Instant::now();
                                    session.auto_relaunch_times.retain(|t| {
                                        now.duration_since(*t).as_secs() < 30 * 60
                                    });
                                    if session.auto_relaunch_times.len() < 3 {
                                        session.auto_relaunch_times.push(now);
                                        self.pending_crash_relaunches.insert(
                                            account_id.clone(),
                                            now + Duration::from_secs(5),
                                        );
                                        scheduled_relaunch = true;
                                        self.logs.warn(
                                            "recovery",
                                            format!(
                                                "Scheduled auto-relaunch for '{acc_label}' in 5s after unexpected exit"
                                            ),
                                        );
                                    }
                                }
                                if self.config.settings.offer_relaunch || scheduled_relaunch {
                                    self.crashed.retain(|c| c.account_id != account_id);
                                    self.crashed.push(CrashedAccountView {
                                        account_id: account_id.clone(),
                                        display_name: acc_label.clone(),
                                        reason,
                                        relaunch_in_secs: scheduled_relaunch.then_some(5),
                                    });
                                }
                            }
                        }
                        RuntimeStage::Disconnected => {
                            session.launch_started_at = None;
                            session.logged_d3d_milestone = false;
                            let was_idle_signed = session.signed_in;
                            session.parked = false;
                            session.signed_in = false;
                            if was_idle_signed {
                                session.status_text = "Ready".into();
                                session.lamp = AccountLamp::Ready;
                            } else {
                                session.status_text = stage.label();
                                session.lamp = AccountLamp::Error;
                            }
                        }
                        _ => {
                            if let Some(t0) = session.launch_started_at {
                                let milestone = match stage {
                                    RuntimeStage::Authenticating => Some("Authenticating".to_string()),
                                    RuntimeStage::LoadingGame => Some("Loading FFXI".to_string()),
                                    RuntimeStage::Lobby => Some("Lobby / GameStart".to_string()),
                                    RuntimeStage::Characters { slot, total } => {
                                        Some(format!("Character select ({slot}/{total})"))
                                    }
                                    RuntimeStage::Confirm => Some("Confirm character".to_string()),
                                    _ => None,
                                };
                                if let Some(label) = milestone {
                                    self.logs.info(
                                        "timing",
                                        format!(
                                            "'{acc_label}' {label} (+{:.2}s)",
                                            t0.elapsed().as_secs_f64()
                                        ),
                                    );
                                }
                            }
                            if matches!(
                                stage,
                                RuntimeStage::LoadingGame | RuntimeStage::Lobby
                            ) {
                                live_sessions_dirty = true;
                            }
                            session.parked = false;
                            if matches!(stage, RuntimeStage::SigningOut) {
                                live_sessions_dirty = true;
                                session.signed_in = false;
                                session.pre_signing_in = false;
                                session.pending_start_after_signin = false;
                                session.launch_started_at = None;
                                if session.shutdown_requested && session.lamp == AccountLamp::Game {
                                    // Keep AccountLamp::Game so the rail row keeps its Force stop button
                                    // clickable while graceful WM_CLOSE / 3.5s watchdog completes.
                                    session.status_text = "Shutting down…".into();
                                    continue;
                                }
                            }
                            session.status_text = stage.label();
                            session.lamp = AccountLamp::Working;
                        }
                    }
                }
                HostEvent::NeedOtp => {
                    changed = true;
                    // Auto-submit RFC 6238 TOTP if saved in Vault, guarding against same-window reuse (POL-5311).
                    if let Some((key_id, secret)) = vault_totp_key_and_secret(&self.vault, &account_id)
                    {
                        match claim_fresh_totp_inner(&mut self.used_totp_codes, &key_id, &secret) {
                            TotpClaim::Ready(code) => {
                                let _ = self
                                    .supervisor
                                    .send(&account_id, HostCommand::SubmitOtp { code });
                                session.needs_otp = false;
                                session.lamp = AccountLamp::Working;
                                session.status_text = "Auto-OTP sent".into();
                                self.logs
                                    .info("vault", format!("Auto-submitted TOTP for '{account_id}'"));
                            }
                            TotpClaim::WaitNextWindow { wait_secs } => {
                                session.needs_otp = false;
                                session.lamp = AccountLamp::Working;
                                session.status_text = format!("Next OTP in {wait_secs}s");
                                let due = Instant::now() + Duration::from_secs(wait_secs);
                                self.pending_otp_resends.retain(|(id, _)| id != &account_id);
                                self.pending_otp_resends.push((account_id.clone(), due));
                                self.logs.info(
                                    "vault",
                                    format!(
                                        "Waiting {wait_secs}s for fresh TOTP window on '{account_id}' to avoid POL-5311"
                                    ),
                                );
                            }
                            TotpClaim::Unavailable => {
                                session.needs_otp = true;
                                session.lamp = AccountLamp::Code;
                                session.status_text = "One-time code".into();
                            }
                        }
                    } else {
                        session.needs_otp = true;
                        session.lamp = AccountLamp::Code;
                        session.status_text = "One-time code".into();
                    }
                }
                HostEvent::FriendRoster {
                    entries,
                    own_status,
                } => {
                    changed = true;
                    if self.social_account_id.as_deref() == Some(account_id.as_str()) {
                        self.social_store.apply_host_roster(entries, own_status);
                        self.save_social_store();
                    } else {
                        let mut store =
                            PolSocialStore::load_or_default(&self.data_dir, &account_id);
                        store.apply_host_roster(entries, own_status);
                        let _ = store.save(&self.data_dir, &account_id);
                    }
                }
                HostEvent::Telemetry(t) => {
                    let prev = session.telemetry.clone();
                    let first_frame = prev.frame_count == 0 && t.frame_count > 0;
                    let state_changed = prev.focused != t.focused
                        || prev.window_hidden != t.window_hidden
                        || prev.gpu_draw_skipped != t.gpu_draw_skipped;
                    let fps_changed_visible =
                        ui_visible && (prev.fps.round() as u32) != (t.fps.round() as u32);
                    if first_frame || state_changed || fps_changed_visible {
                        changed = true;
                    }
                    session.telemetry = t.clone();
                    // Automatically remember live FFXI window moves/resizes once settled.
                    // On tiling Wayland (Niri), query real compositor output & geometry over IPC
                    // instead of XWayland's synthetic GetWindowRect offsets.
                    let win_ctrl = self
                        .linux_compositor
                        .map(LinuxCompositor::window_control_mode)
                        .unwrap_or(WindowControlMode::DirectWin32);
                    match win_ctrl {
                        WindowControlMode::CompositorIpc(comp) => {
                            if !t.window_hidden
                                && t.frame_count >= 120
                                && self.pending_wayland_arranges.is_empty()
                                && self.last_wayland_remember_poll.elapsed() >= Duration::from_secs(3)
                                && let Some(acc_idx) =
                                    self.config.accounts.iter().position(|a| a.id == account_id)
                            {
                                self.last_wayland_remember_poll = Instant::now();
                                let acc_names: Vec<&str> = self
                                    .config
                                    .accounts
                                    .iter()
                                    .map(|a| a.name.as_str())
                                    .collect();
                                let slot = self
                                    .config
                                    .accounts
                                    .iter()
                                    .take(acc_idx)
                                    .filter(|a| {
                                        self.sessions.get(&a.id).is_some_and(|s| {
                                            s.is_live_game() && !s.telemetry.window_hidden
                                        })
                                    })
                                    .count();
                                let acc_name = self.config.accounts[acc_idx].name.as_str();
                                if let Some((rx, ry, rw, rh)) = query_linux_compositor_window_rect(
                                    comp,
                                    &self.monitors,
                                    acc_name,
                                    t.window_title.as_deref(),
                                    &acc_names,
                                    slot,
                                ) {
                                    if let Some(sess) = self.sessions.get_mut(&account_id) {
                                        sess.telemetry.window_rect = Some((rx, ry, rw, rh));
                                    }
                                    if self.config.settings.remember_windows
                                        && remember_window_rect_in_memory(
                                            &mut self.config,
                                            acc_idx,
                                            rx,
                                            ry,
                                            rw,
                                            rh,
                                        )
                                    {
                                        self.pending_layout_save_due =
                                            Some(Instant::now() + Duration::from_secs(2));
                                    }
                                }
                            }
                        }
                        WindowControlMode::WaylandSizeOnly => {}
                        WindowControlMode::DirectWin32 => {
                            if self.config.settings.remember_windows
                                && !t.window_hidden
                                && t.frame_count >= 60
                                && let Some(rect @ (rx, ry, rw, rh)) = t.window_rect
                                && rw >= 320
                                && rh >= 240
                                && rx > -16_000
                                && ry > -16_000
                            {
                                if session.pending_window_rect == Some(rect) {
                                    if let Some(acc_idx) = self
                                        .config
                                        .accounts
                                        .iter()
                                        .position(|a| a.id == account_id)
                                        && remember_window_rect_in_memory(
                                            &mut self.config,
                                            acc_idx,
                                            rx,
                                            ry,
                                            rw,
                                            rh,
                                        )
                                    {
                                        self.pending_layout_save_due =
                                            Some(Instant::now() + Duration::from_secs(2));
                                    }
                                } else {
                                    session.pending_window_rect = Some(rect);
                                }
                            }
                        }
                    }
                }
                HostEvent::FatalError { message } => {
                    changed = true;
                    session.launch_started_at = None;
                    session.logged_d3d_milestone = false;
                    session.lamp = AccountLamp::Error;
                    session.status_text = message;
                }
                HostEvent::CrashNotice { summary, .. } => {
                    changed = true;
                    session.launch_started_at = None;
                    session.logged_d3d_milestone = false;
                    session.lamp = AccountLamp::Error;
                    session.status_text = format!("Crashed: {summary}");
                }
                HostEvent::Log {
                    target, message, ..
                } => {
                    changed = true;
                    if target == "d3d8"
                        && !session.logged_d3d_milestone
                        && message.starts_with("D3D8 CreateDevice active")
                    {
                        session.logged_d3d_milestone = true;
                        if let Some(t0) = session.launch_started_at {
                            self.logs.info(
                                "timing",
                                format!(
                                    "'{acc_label}' D3D8 window live (+{:.2}s)",
                                    t0.elapsed().as_secs_f64()
                                ),
                            );
                        }
                        // On tiling Wayland (Niri/Hyprland/Sway), apply saved monitor/size natively
                        // via compositor IPC once the XWayland toplevel has mapped.
                        if self
                            .linux_compositor
                            .is_some_and(LinuxCompositor::is_tiling_wayland)
                            && self.config.settings.restore_windows_on_launch
                            && let Some(acc_idx) =
                                self.config.accounts.iter().position(|a| a.id == account_id)
                        {
                            let acc = &self.config.accounts[acc_idx];
                            if acc.virtual_config.window_pos.is_some()
                                || self.config.settings.layout_monitor.is_some()
                            {
                                self.pending_wayland_arranges.retain(|&(i, _)| i != acc_idx);
                                self.pending_wayland_arranges
                                    .push((acc_idx, Instant::now() + Duration::from_millis(350)));
                            }
                        }
                    }
                }
            }
        }
        if live_sessions_dirty {
            self.sync_live_sessions_file();
        }
        #[cfg(not(test))]
        if discord_presence_dirty && self.config.settings.discord_rpc {
            self.sync_discord_presence();
        }
        #[cfg(test)]
        let _ = discord_presence_dirty;
        for acc_id in auto_roster_ids {
            let _ = self.supervisor.send(&acc_id, HostCommand::ReadFriendRoster);
        }
        // Periodically verify detected external/pre-reattach FFXI windows so they return
        // to Ready once the user exits FFXI.
        let ext_poll_interval = if self
            .sessions
            .values()
            .any(|s| s.external_live && s.shutdown_requested)
        {
            Duration::from_secs(1)
        } else {
            Duration::from_secs(3)
        };
        if self.last_external_window_poll.elapsed() >= ext_poll_interval
            && self.sessions.values().any(|s| s.external_live)
        {
            self.last_external_window_poll = Instant::now();
            let comp = self.linux_compositor;
            for acc in &self.config.accounts {
                let is_ext = self
                    .sessions
                    .get(&acc.id)
                    .is_some_and(|s| s.external_live && !self.supervisor.has_host(&acc.id));
                let loader_pid = self.sessions.get(&acc.id).and_then(|s| s.external_pid);
                let gone = match loader_pid {
                    Some(pid) => !crate::bootloader::is_running(pid),
                    None => !has_live_ffxi_window_for_account(comp, &acc.name),
                };
                if is_ext && gone {
                    if let Some(s) = self.sessions.get_mut(&acc.id) {
                        s.external_live = false;
                        s.external_pid = None;
                        s.shutdown_requested = false;
                        s.lamp = AccountLamp::Ready;
                        s.status_text = "Ready".into();
                        s.started_at = None;
                        s.started_clock = None;
                    }
                    self.logs.info(
                        "engine",
                        format!("Detected FFXI window for '{}' closed — returning to Ready", acc.name),
                    );
                    changed = true;
                }
            }
        }
        for id in auto_start_after_signin_ids {
            if let Some(idx) = self.config.accounts.iter().position(|a| a.id == id) {
                self.launch_index(idx);
            }
        }
        let now_relaunch = Instant::now();
        let mut due_crash_relaunches: Vec<String> = Vec::new();
        self.pending_crash_relaunches.retain(|id, due| {
            if now_relaunch >= *due {
                due_crash_relaunches.push(id.clone());
                false
            } else {
                true
            }
        });
        if !self.pending_crash_relaunches.is_empty()
            && self.last_crash_countdown_tick.elapsed() >= Duration::from_millis(500)
        {
            self.last_crash_countdown_tick = now_relaunch;
            changed = true;
        }
        for id in due_crash_relaunches {
            self.crashed.retain(|c| c.account_id != id);
            if let Some(idx) = self.config.accounts.iter().position(|a| a.id == id) {
                self.logs.warn(
                    "recovery",
                    format!(
                        "Auto-relaunching '{}' after unexpected exit",
                        self.config.accounts[idx].name
                    ),
                );
                self.launch_index(idx);
                changed = true;
            }
        }

        // Flush scheduled native Wayland post-launch placements once XWayland surfaces have mapped.
        let now_inst = Instant::now();
        for idx in drain_due(&mut self.pending_wayland_arranges, now_inst) {
            self.apply_saved_or_preset_rect_live(idx, true, false);
        }

        // Flush any deferred TOTP multibox launches whose fresh 30-second window has arrived.
        for idx in drain_due(&mut self.deferred_totp_launches, now_inst) {
            if let Some(acc) = self.config.accounts.get(idx)
                && let Some(sess) = self.sessions.get_mut(&acc.id)
                && sess.status_text.starts_with("Next OTP")
            {
                sess.lamp = AccountLamp::Ready;
                sess.status_text = "Ready".into();
            }
            self.launch_index(idx);
            changed = true;
        }

        // Flush any deferred OTP resends for running hosts waiting on the next 30-second window.
        for acc_id in drain_due(&mut self.pending_otp_resends, now_inst) {
            if let Some((key_id, secret)) = vault_totp_key_and_secret(&self.vault, &acc_id)
                && let TotpClaim::Ready(code) =
                    claim_fresh_totp_inner(&mut self.used_totp_codes, &key_id, &secret)
            {
                let _ = self
                    .supervisor
                    .send(&acc_id, HostCommand::SubmitOtp { code });
                if let Some(sess) = self.sessions.get_mut(&acc_id) {
                    sess.needs_otp = false;
                    sess.lamp = AccountLamp::Working;
                    sess.status_text = "Auto-OTP sent".into();
                }
                self.logs
                    .info("vault", format!("Sent fresh-window TOTP for '{acc_id}'"));
                changed = true;
            }
        }
        // Drain any staggered background Pre-Sign-In requests whose due time has arrived.
        for idx in drain_due(&mut self.pending_presigns, now_inst) {
            if self
                .config
                .accounts
                .get(idx)
                .is_some_and(|a| a.effective_pre_sign_in(self.config.settings.pre_sign_in))
            {
                self.pre_sign_in_index(idx);
                changed = true;
            }
        }
        // Flush debounced `remember_windows` config saves once settled (avoids per-move disk syncs).
        if let Some(due) = self.pending_layout_save_due
            && now_inst >= due
        {
            self.pending_layout_save_due = None;
            self.save_config();
        }
        // Keep Linux Wayland compositors' authoritative window focus synced into live Wine hosts
        // so Eco / Zero-GPU / Ghost activate immediately whenever focus moves to native apps.
        self.sync_compositor_focus(false);
        changed
    }

    /// Execute one action inside the engine.
    pub fn dispatch(&mut self, action: EngineAction) {
        match action {
            EngineAction::ToggleTheme
            | EngineAction::TogglePrivacy
            | EngineAction::ToggleShowLookbar
            | EngineAction::ToggleCloseGamesInstantly
            | EngineAction::ToggleOfferRelaunch
            | EngineAction::ToggleAutoRelaunchCrashes
            | EngineAction::ToggleMuteBgBoxes
            | EngineAction::ToggleRecordPlaytime
            | EngineAction::ToggleRememberWindows
            | EngineAction::ToggleRestoreWindowsOnLaunch
            | EngineAction::ToggleRestoreWindowSize
            | EngineAction::ToggleBackupBeforeUpdate
            | EngineAction::ToggleLaunchCompanions
            | EngineAction::ToggleControllerNavigation => {
                let s = &mut self.config.settings;
                let flag = match action {
                    EngineAction::ToggleTheme => &mut s.light_theme,
                    EngineAction::TogglePrivacy => &mut s.privacy_mode,
                    EngineAction::ToggleShowLookbar => &mut s.show_lookbar,
                    EngineAction::ToggleCloseGamesInstantly => &mut s.close_games_instantly,
                    EngineAction::ToggleOfferRelaunch => &mut s.offer_relaunch,
                    EngineAction::ToggleAutoRelaunchCrashes => &mut s.auto_relaunch_crashes,
                    EngineAction::ToggleMuteBgBoxes => &mut s.mute_bg_boxes,
                    EngineAction::ToggleRecordPlaytime => &mut s.record_playtime,
                    EngineAction::ToggleRememberWindows => &mut s.remember_windows,
                    EngineAction::ToggleRestoreWindowsOnLaunch => &mut s.restore_windows_on_launch,
                    EngineAction::ToggleRestoreWindowSize => &mut s.restore_window_size,
                    EngineAction::ToggleBackupBeforeUpdate => &mut s.backup_before_update,
                    EngineAction::ToggleLaunchCompanions => &mut s.launch_companions,
                    EngineAction::ToggleControllerNavigation => &mut s.controller_navigation,
                    _ => unreachable!(),
                };
                *flag = !*flag;
                self.save_config();
            }
            EngineAction::ToggleDiscordRpc => {
                self.config.settings.discord_rpc = !self.config.settings.discord_rpc;
                self.discord_status = if self.config.settings.discord_rpc {
                    DiscordStatus::Waiting
                } else {
                    self.discord_worker.disable();
                    DiscordStatus::Disabled
                };
                self.save_config();
                if self.config.settings.discord_rpc {
                    self.sync_discord_presence();
                }
            }
            EngineAction::ToggleGlobalHotkeys => {
                self.config.settings.global_hotkeys = !self.config.settings.global_hotkeys;
                self.hotkeys.apply(
                    self.config.settings.global_hotkeys,
                    &self.config.settings.hotkeys,
                );
                self.logs.info(
                    "hotkeys",
                    format!(
                        "Global multibox hotkeys {}",
                        if self.config.settings.global_hotkeys {
                            "enabled"
                        } else {
                            "disabled"
                        }
                    ),
                );
                self.save_config();
            }
            EngineAction::SetKeyBinding { action, binding } => {
                let label = binding
                    .as_ref()
                    .map(|b| b.label.clone())
                    .unwrap_or_else(|| "Not set".into());
                self.config.settings.hotkeys.set_key(&action, binding);
                self.apply_hotkey_binding("Keyboard", &action, &label);
            }
            EngineAction::SetPadBinding { action, binding } => {
                let label = binding
                    .as_ref()
                    .map(|b| b.label.clone())
                    .unwrap_or_else(|| "Not set".into());
                self.config.settings.hotkeys.set_pad(&action, binding);
                self.apply_hotkey_binding("Controller", &action, &label);
            }
            EngineAction::SetPadSwapBindings { next, prev } => {
                let next_lbl = next
                    .as_ref()
                    .map(|b| b.label.clone())
                    .unwrap_or_else(|| "Not set".into());
                let prev_lbl = prev
                    .as_ref()
                    .map(|b| b.label.clone())
                    .unwrap_or_else(|| "Not set".into());
                self.config
                    .settings
                    .hotkeys
                    .set_pad(&HotkeyAction::CycleNext, next);
                self.config
                    .settings
                    .hotkeys
                    .set_pad(&HotkeyAction::CyclePrev, prev);
                self.hotkeys.apply(
                    self.config.settings.global_hotkeys,
                    &self.config.settings.hotkeys,
                );
                self.logs.info(
                    "hotkeys",
                    format!("Controller window swap -> Next: {next_lbl}, Prev: {prev_lbl}"),
                );
                self.save_config();
            }
            EngineAction::ToggleWarmStandby => {
                self.config.settings.warm_standby = !self.config.settings.warm_standby;
                let enabled = self.config.settings.warm_standby;
                self.save_config();
                self.logs.info(
                    "engine",
                    format!(
                        "Warm standby {}",
                        if enabled { "enabled" } else { "disabled" }
                    ),
                );
                if enabled {
                    self.spawn_startup_prefetch_all();
                    if !self.config.settings.pre_sign_in {
                        for inst_id in self.ready_retail_install_ids() {
                            self.maybe_park_warm_standby_for_install(&inst_id);
                        }
                    }
                } else {
                    self.sign_out_parked_hosts();
                }
            }
            EngineAction::TogglePreSignIn => {
                self.config.settings.pre_sign_in = !self.config.settings.pre_sign_in;
                let enabled = self.config.settings.pre_sign_in;
                self.save_config();
                self.logs.info(
                    "engine",
                    format!(
                        "Pre-sign-in to PlayOnline {}",
                        if enabled { "enabled" } else { "disabled" }
                    ),
                );
                if enabled {
                    for inst_id in self.ready_retail_install_ids() {
                        self.queue_auto_presign_for_install(&inst_id);
                    }
                } else {
                    let global = self.config.settings.pre_sign_in;
                    let accounts = &self.config.accounts;
                    self.pending_presigns.retain(|&(idx, _)| {
                        accounts
                            .get(idx)
                            .is_some_and(|a| a.effective_pre_sign_in(global))
                    });
                }
            }
            EngineAction::ToggleKeepSignedIn => {
                self.config.settings.keep_signed_in = !self.config.settings.keep_signed_in;
                let enabled = self.config.settings.keep_signed_in;
                self.save_config();
                self.logs.info(
                    "engine",
                    format!(
                        "Keep signed in after closing FFXI {}",
                        if enabled { "enabled" } else { "disabled" }
                    ),
                );
                for acc in &self.config.accounts {
                    if !acc.target.is_private() && self.supervisor.has_host(&acc.id) {
                        let _ = self
                            .supervisor
                            .send(&acc.id, HostCommand::SetKeepSignedIn { enabled });
                    }
                }
            }
            EngineAction::SetAccountWindowRect {
                idx,
                x,
                y,
                width,
                height,
                resize_live,
            } => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    let acc_id = acc.id.clone();
                    let w = width.clamp(640, 7680);
                    let h = height.clamp(480, 4320);
                    acc.virtual_config.window_pos = Some((x, y));
                    acc.virtual_config.window_size = Some((w, h));
                    let win_mode = acc.virtual_config.dwords.get("0034").copied().unwrap_or(3);
                    if let Some(s) = self.sessions.get_mut(&acc_id) {
                        s.pending_window_rect = None;
                    }
                    self.last_wayland_remember_poll = Instant::now();
                    self.save_config();
                    if win_mode != 0 {
                        let apply_size = resize_live || self.config.settings.restore_window_size;
                        self.apply_window_rect_live(idx, x, y, w, h, apply_size, false, false);
                    }
                }
            }
            EngineAction::NudgeAccountWindow { idx, dx, dy } => {
                if idx < self.config.accounts.len() {
                    let fallback_rect = compute_multi_monitor_layout_rects(
                        self.config.settings.layout_preset.as_str(),
                        self.config.accounts.len(),
                        &self.monitors,
                        self.config.settings.layout_monitor,
                    )
                    .get(idx)
                    .copied();
                    let acc = &mut self.config.accounts[idx];
                    let acc_id = acc.id.clone();
                    let (cx, cy) = acc
                        .virtual_config
                        .window_pos
                        .or_else(|| fallback_rect.map(|(fx, fy, _, _)| (fx, fy)))
                        .unwrap_or((0, 0));
                    if acc.virtual_config.window_pos.is_none()
                        && acc.virtual_config.window_size.is_none()
                        && let Some((_, _, fw, fh)) = fallback_rect
                    {
                        acc.virtual_config.window_size =
                            Some((fw.clamp(640, 7680) as u32, fh.clamp(480, 4320) as u32));
                    }
                    let (nx, ny) = (cx + dx, cy + dy);
                    acc.virtual_config.window_pos = Some((nx, ny));
                    let (rw, rh) = acc.virtual_config.window_size.unwrap_or((1920, 1080));
                    let win_mode = acc.virtual_config.dwords.get("0034").copied().unwrap_or(3);
                    if let Some(s) = self.sessions.get_mut(&acc_id) {
                        s.pending_window_rect = None;
                    }
                    self.last_wayland_remember_poll = Instant::now();
                    self.save_config();
                    if win_mode != 0 {
                        self.apply_window_rect_live(idx, nx, ny, rw, rh, false, false, false);
                    }
                }
            }
            EngineAction::CycleBackupKeepCount => {
                self.config.settings.backup_keep_count = match self.config.settings.backup_keep_count
                {
                    5 => 10,
                    10 => 20,
                    20 => 50,
                    _ => 5,
                };
                self.save_config();
            }
            EngineAction::SetLayoutPreset(preset) => {
                self.apply_layout_change(|s| s.layout_preset = preset);
            }
            EngineAction::SetLayoutMonitor(mon) => {
                self.apply_layout_change(|s| s.layout_monitor = mon);
            }
            EngineAction::ApplyLayoutNow => {
                self.clear_pending_window_rects();
                self.auto_tile_running();
            }
            EngineAction::ForgetAccountWindow(idx) => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    let acc_id = acc.id.clone();
                    acc.virtual_config.window_pos = None;
                    acc.virtual_config.window_size = None;
                    if let Some(s) = self.sessions.get_mut(&acc_id) {
                        s.pending_window_rect = None;
                    }
                    self.last_wayland_remember_poll = Instant::now();
                    self.save_config();
                    self.apply_saved_or_preset_rect_live(idx, false, true);
                }
            }
            EngineAction::ResetAllWindowLayouts => {
                self.config.settings.layout_monitor = None;
                for acc in &mut self.config.accounts {
                    acc.virtual_config.window_pos = None;
                    acc.virtual_config.window_size = None;
                }
                self.clear_pending_window_rects();
                self.save_config();
                for idx in self.running_account_indices() {
                    self.apply_saved_or_preset_rect_live(idx, false, true);
                }
                self.logs.info("layout", "Cleared all remembered window layouts");
            }
            EngineAction::RecheckSystemHealth => {
                self.system_health = probe_system_health();
                self.game_compat = probe_game_compat_for_install(
                    &self.config.installations,
                    self.selected_install_id(),
                );
                self.logs.info(
                    "system",
                    format!(
                        "System components checked: DirectPlay={}, DX9c={}, VC++x86={}",
                        self.system_health.directplay.installed,
                        self.system_health.directx9.installed,
                        self.system_health.vcredist_x86.installed
                    ),
                );
            }
            EngineAction::InstallPrereq(component) => {
                if self.prereq_job.as_ref().is_some_and(|j| j.active) {
                    return;
                }
                self.prereq_cancel
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                self.prereq_job = Some(PrereqJobProgress {
                    component,
                    active: true,
                    stage: "Preparing…".into(),
                    detail: component.action_label().into(),
                    percent: 2,
                    restart_required: false,
                    error: None,
                });
                self.logs.info(
                    "system",
                    format!("Starting guided setup for {}", component.title()),
                );
                prereqs::spawn_install_prereq(
                    component,
                    self.prereq_cancel.clone(),
                    self.prereq_tx.clone(),
                );
            }
            EngineAction::CancelPrereqJob => {
                self.prereq_cancel
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                self.logs
                    .info("system", "Cancellation requested for Windows component setup");
            }
            EngineAction::OpenWindowsFeatures => match prereqs::open_windows_optional_features() {
                Ok(()) => self.logs.info(
                    "system",
                    "Opened Windows Features (Legacy Components → DirectPlay)",
                ),
                Err(err) => self.logs.warn("system", err),
            },
            EngineAction::CycleAhServer => {
                let pos = FFXIAH_SERVERS
                    .iter()
                    .position(|(s, _)| s.eq_ignore_ascii_case(&self.config.settings.ah_server))
                    .unwrap_or(0);
                self.config.settings.ah_server =
                    FFXIAH_SERVERS[(pos + 1) % FFXIAH_SERVERS.len()].0.into();
                self.save_config();
            }
            EngineAction::SetAhServer(server) => {
                if let Some(&(canonical, _)) = FFXIAH_SERVERS
                    .iter()
                    .find(|(s, _)| s.eq_ignore_ascii_case(server.trim()))
                {
                    self.config.settings.ah_server = canonical.into();
                    self.save_config();
                }
            }
            EngineAction::SetNewsFilter(filter) => {
                self.news_filter = filter;
            }
            EngineAction::RefreshNews => {
                self.spawn_news_fetch();
            }
            EngineAction::DiscoverInstalls => {
                let prefix_hints: Vec<PathBuf> = self
                    .config
                    .settings
                    .install_prefix_dir
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .into_iter()
                    .collect();
                self.discovered = discover_environment_with_hints(&prefix_hints);
                self.monitors = discover_monitors();
                self.refresh_hook_profiles();
                self.refresh_installer_status();
                let mut added = 0usize;
                for inst in &self.discovered.installations {
                    if !self
                        .config
                        .installations
                        .iter()
                        .any(|e| e.ffxi_dir.eq_ignore_ascii_case(&inst.ffxi_dir))
                    {
                        self.config.installations.insert(0, inst.clone());
                        added += 1;
                    }
                }
                let rebound = rebind_placeholder_retail_accounts(&mut self.config, &self.logs);
                self.install_versions = probe_install_versions(&self.config.installations);
                self.game_compat = probe_game_compat_for_install(
                    &self.config.installations,
                    self.selected_install_id(),
                );
                let pol_dirs: Vec<&str> = self
                    .config
                    .installations
                    .iter()
                    .map(|i| i.pol_dir.as_str())
                    .collect();
                self.pol_portrait_dir = discover_pol_portrait_dir(&pol_dirs);
                self.pol_portrait_sheets = self
                    .pol_portrait_dir
                    .as_deref()
                    .map(list_pol_portrait_sheets)
                    .unwrap_or_default();
                self.spawn_retail_update_checks();
                self.refresh_fs_probe_cache();
                self.maybe_auto_install_dgvoodoo();
                self.logs.info(
                    "discovery",
                    format!(
                        "Install scan finished: {} detected ({} new), Windower={}, Ashita={}",
                        self.discovered.installations.len(),
                        added,
                        self.discovered.windower_hook_dll.is_some(),
                        self.discovered.ashita_dll.is_some()
                    ),
                );
                if added > 0 || rebound > 0 {
                    self.save_config();
                }
            }
            EngineAction::ImportFromPlayOnline { path, region } => {
                let resolved = if let Some(explicit) = path {
                    let inferred_region = region.unwrap_or_else(|| {
                        let norm = explicit.to_string_lossy().to_ascii_lowercase();
                        self.config
                            .installations
                            .iter()
                            .find(|i| {
                                !i.pol_dir.is_empty()
                                    && norm.starts_with(&i.pol_dir.to_ascii_lowercase())
                            })
                            .or_else(|| self.config.installations.iter().find(|i| !i.patch_locked))
                            .map(|i| i.region)
                            .unwrap_or(Region::Us)
                    });
                    Some((inferred_region, explicit))
                } else {
                    discover_playonline_member_files(&self.config.installations)
                        .into_iter()
                        .next()
                };
                let Some((resolved_region, login_w_path)) = resolved else {
                    self.logs.warn(
                        "import",
                        "No PlayOnline Viewer login_w.bin detected — browse for login_w.bin manually.",
                    );
                    return;
                };
                let install_id = self
                    .config
                    .installations
                    .iter()
                    .find(|i| !i.patch_locked && i.region == resolved_region)
                    .or_else(|| self.config.installations.iter().find(|i| !i.patch_locked))
                    .map(|i| i.id.clone());
                match import_from_playonline(&login_w_path, resolved_region, install_id.as_deref())
                {
                    Ok(bundle) if bundle.accounts.is_empty() => {
                        self.logs.warn(
                            "import",
                            format!(
                                "PlayOnline member file {} has no active member accounts",
                                login_w_path.display()
                            ),
                        );
                    }
                    Ok(bundle) => self.apply_import_bundle(bundle),
                    Err(err) => self
                        .logs
                        .error("import", format!("PlayOnline import failed: {err}")),
                }
            }
            EngineAction::ImportFromForest => {
                self.run_dir_import(
                    "Forest",
                    "Forest data folder not found",
                    forest_data_dir(),
                    import_from_forest,
                );
            }
            EngineAction::SelectAccount(idx) => {
                if idx < self.config.accounts.len() {
                    self.selected_account = idx;
                    self.game_compat = probe_game_compat_for_install(
                        &self.config.installations,
                        self.selected_install_id(),
                    );
                }
            }
            EngineAction::StepSelectedAccount(delta) => {
                let len = self.config.accounts.len();
                if len > 0 {
                    let cur = self.selected_account as isize;
                    let next = (cur + delta).rem_euclid(len as isize) as usize;
                    self.selected_account = next;
                    self.game_compat = probe_game_compat_for_install(
                        &self.config.installations,
                        self.selected_install_id(),
                    );
                }
            }
            EngineAction::ToggleAccountPick(idx) => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    acc.checked = !acc.checked;
                    self.save_config();
                }
            }
            EngineAction::TogglePickAll => {
                let all = !self.config.accounts.is_empty()
                    && self.config.accounts.iter().all(|a| a.checked);
                for acc in &mut self.config.accounts {
                    acc.checked = !all;
                }
                self.save_config();
            }
            EngineAction::SelectAccountsFilter(filter) => {
                self.apply_account_selection_filter(filter, false);
            }
            EngineAction::SelectAccountsFilterAdd(filter) => {
                self.apply_account_selection_filter(filter, true);
            }
            EngineAction::SelectAccountRange { from, to } => {
                self.dispatch(EngineAction::SetAccountCheckedRange {
                    from,
                    to,
                    checked: true,
                });
            }
            EngineAction::SetAccountCheckedRange { from, to, checked } => {
                let len = self.config.accounts.len();
                if len > 0 {
                    let lo = from.min(to).min(len - 1);
                    let hi = from.max(to).min(len - 1);
                    let mut changed = false;
                    for acc in &mut self.config.accounts[lo..=hi] {
                        if acc.checked != checked {
                            acc.checked = checked;
                            changed = true;
                        }
                    }
                    if changed {
                        self.save_config();
                    }
                }
            }
            EngineAction::SaveAccountGroup(raw_name) => {
                let name = raw_name.trim().to_string();
                let picked_ids: Vec<String> = self
                    .config
                    .accounts
                    .iter()
                    .filter(|a| a.checked)
                    .map(|a| a.id.clone())
                    .collect();
                if !name.is_empty() && !picked_ids.is_empty() {
                    if let Some(existing) = self
                        .config
                        .groups
                        .iter_mut()
                        .find(|g| g.name.eq_ignore_ascii_case(&name))
                    {
                        existing.account_ids = picked_ids;
                    } else {
                        let id = format!("grp-{}", self.config.groups.len() + 1);
                        self.config.groups.push(AccountGroup {
                            id,
                            name: name.clone(),
                            account_ids: picked_ids,
                        });
                    }
                    self.logs.info("accounts", format!("Saved selection group '{name}'"));
                    self.save_config();
                }
            }
            EngineAction::RenameAccountGroup { group_id, new_name } => {
                let trimmed = new_name.trim().to_string();
                if !trimmed.is_empty()
                    && let Some(grp) = self.config.groups.iter_mut().find(|g| g.id == group_id)
                {
                    let old = std::mem::replace(&mut grp.name, trimmed.clone());
                    self.logs.info(
                        "accounts",
                        format!("Renamed selection group '{old}' -> '{trimmed}'"),
                    );
                    self.save_config();
                }
            }
            EngineAction::ApplyAccountGroup(group_id) => {
                self.apply_account_group(&group_id, false);
            }
            EngineAction::ApplyAccountGroupAdd(group_id) => {
                self.apply_account_group(&group_id, true);
            }
            EngineAction::DeleteAccountGroup(group_id) => {
                self.config.groups.retain(|g| g.id != group_id);
                self.save_config();
            }
            EngineAction::ToggleAccountMuteBg(idx) => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    acc.mute_in_background = !acc.mute_in_background;
                    self.save_config();
                }
            }
            EngineAction::CycleAccountEco(idx) => {
                if let Some(acc) = self.config.accounts.get(idx) {
                    let next = match acc.eco {
                        EcoMode::Full => EcoMode::default_eco(),
                        EcoMode::EcoFps { .. } => EcoMode::default_zero_gpu(),
                        EcoMode::ZeroGpu { .. } => EcoMode::default_ghost(),
                        EcoMode::Ghost { .. } => EcoMode::Full,
                    };
                    self.dispatch(EngineAction::SetAccountEco { idx, mode: next });
                }
            }
            EngineAction::SetAccountEco { idx, mode } => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    acc.eco = mode;
                    let acc_id = acc.id.clone();
                    let acc_name = acc.name.clone();
                    let _ = self.supervisor.send(&acc_id, HostCommand::SetEcoMode(mode));
                    self.logs.info(
                        format!("eco::{acc_name}"),
                        format!("Background mode -> {}", mode.label()),
                    );
                    self.save_config();
                    // Immediately push authoritative Wayland compositor focus so switching to
                    // Zero-GPU / Ghost from Crystal Launcher takes effect in <20 ms.
                    self.sync_compositor_focus(true);
                }
            }
            EngineAction::UpdateAccountHook { idx, hook } => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    acc.hook = hook;
                    self.save_config();
                }
            }
            EngineAction::SetAccountWindowerProfile { idx, profile } => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    acc.windower_profile = profile.filter(|s| !s.trim().is_empty());
                    self.save_config();
                }
            }
            EngineAction::SetAccountAshitaIni { idx, ini } => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    acc.ashita_ini = ini.filter(|s| !s.trim().is_empty());
                    self.save_config();
                }
            }
            EngineAction::UpdateAccountIdentity {
                idx,
                name,
                pol_id,
                install_id,
                target,
            } => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    if !name.trim().is_empty() {
                        acc.name = name.trim().to_string();
                    }
                    acc.pol_id = pol_id.trim().to_ascii_uppercase();
                    if !install_id.is_empty() {
                        acc.install_id = install_id;
                    }
                    acc.target = target;
                    self.logs.info(
                        "accounts",
                        format!("Updated profile '{}' ({})", acc.name, acc.target.short_name()),
                    );
                    self.game_compat = probe_game_compat_for_install(
                        &self.config.installations,
                        self.selected_install_id(),
                    );
                    self.save_config();
                }
            }
            EngineAction::SaveAccountCredentials { idx, mut creds } => {
                if let Some(acc) = self.config.accounts.get(idx) {
                    let id = acc.id.clone();
                    let name = acc.name.clone();
                    // Smart merge: preserve existing vaulted secrets when a form field is left blank.
                    // Explicit empty string (`Some("")`) clears TOTP, while `None` preserves it.
                    let mut merged = self.vault.get(&id).cloned().unwrap_or_default();
                    if !creds.se_id.trim().is_empty() {
                        merged.se_id = creds.se_id.trim().to_string();
                    }
                    if !creds.se_password.is_empty() {
                        merged.se_password = std::mem::take(&mut creds.se_password);
                    }
                    if !creds.pol_password.is_empty() {
                        merged.pol_password = std::mem::take(&mut creds.pol_password);
                    }
                    if !creds.lsb_username.trim().is_empty() {
                        merged.lsb_username = creds.lsb_username.trim().to_string();
                    }
                    if !creds.lsb_password.is_empty() {
                        merged.lsb_password = std::mem::take(&mut creds.lsb_password);
                    }
                    if let Some(secret) = creds.totp_secret.take() {
                        let trimmed = secret.trim();
                        if trimmed.is_empty() {
                            merged.totp_secret = None;
                        } else {
                            merged.totp_secret = Some(trimmed.to_string());
                        }
                    }
                    if self.vault.access_error.is_some() {
                        self.vault.set_temporary(id, merged);
                        self.logs.warn(
                            "vault",
                            format!(
                                "Keyring is locked — kept credentials for '{name}' in memory for this session only"
                            ),
                        );
                    } else {
                        self.vault.set(id.clone(), merged.clone());
                        match self.vault.save(&self.data_dir) {
                            Ok(()) => self.logs.info(
                                "vault",
                                format!("Saved OS-encrypted credentials for '{name}'"),
                            ),
                            Err(err) => {
                                let msg = format!("Failed to seal credential vault: {err}");
                                self.vault.access_error = Some(msg.clone());
                                self.vault.set_temporary(id, merged);
                                self.logs.error(
                                    "vault",
                                    format!(
                                        "{msg} — kept credentials for '{name}' in session memory only"
                                    ),
                                );
                            }
                        }
                    }
                }
            }
            EngineAction::ClearAccountCredentials(idx) => {
                if let Some(acc) = self.config.accounts.get(idx) {
                    let id = acc.id.clone();
                    let name = acc.name.clone();
                    self.vault.remove(&id);
                    let _ = self.vault.save(&self.data_dir);
                    self.logs
                        .info("vault", format!("Cleared vaulted credentials for '{name}'"));
                }
            }
            EngineAction::SetAccountAutoLogin { idx, slot } => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    acc.auto_login_slot = slot.map(|s| s.clamp(1, 16));
                    self.save_config();
                }
            }
            EngineAction::SetAccountPreSignIn { idx, mode } => {
                let global = self.config.settings.pre_sign_in;
                let Some((acc_id, acc_name, inst_id, eff)) = self.config.accounts.get_mut(idx).map(|acc| {
                    acc.pre_sign_in = mode;
                    let eff = acc.effective_pre_sign_in(global);
                    (acc.id.clone(), acc.name.clone(), acc.install_id.clone(), eff)
                }) else {
                    return;
                };
                self.save_config();
                self.logs.info(
                    "accounts",
                    format!(
                        "Auto pre-sign-in for '{}' {}",
                        acc_name,
                        if eff { "enabled" } else { "disabled" }
                    ),
                );
                if eff {
                    let ready = self
                        .install_update_status
                        .get(&inst_id)
                        .is_some_and(InstallUpdateStatus::is_up_to_date);
                    if ready {
                        self.queue_auto_presign_for_install(&inst_id);
                    }
                } else {
                    self.pending_presigns.retain(|&(i, _)| i != idx);
                    let only_presigned = self
                        .sessions
                        .get(&acc_id)
                        .is_some_and(|s| s.signed_in || s.pre_signing_in);
                    if only_presigned {
                        self.sign_out_index(idx);
                    }
                }
            }
            EngineAction::ToggleAccountIdleGuard(idx) => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    acc.prevent_idle_priority = !acc.prevent_idle_priority;
                    let _ = self.supervisor.send(
                        &acc.id,
                        HostCommand::SetPreventIdlePriority {
                            prevent: acc.prevent_idle_priority,
                        },
                    );
                    self.save_config();
                }
            }
            EngineAction::ToggleAccountPadBlock(idx) => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    acc.block_unfocused_pad = !acc.block_unfocused_pad;
                    self.save_config();
                }
            }
            EngineAction::SetAccountResolution { idx, width, height } => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    // `0001` = width, `0002` = height
                    acc.virtual_config.dwords.insert("0001".into(), width);
                    acc.virtual_config.dwords.insert("0002".into(), height);
                    self.save_config();
                }
            }
            EngineAction::SetAccountMenuResolution { idx, size } => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    match size {
                        Some((w, h)) => {
                            acc.virtual_config.dwords.insert("0037".into(), w);
                            acc.virtual_config.dwords.insert("0038".into(), h);
                        }
                        None => {
                            acc.virtual_config.dwords.remove("0037");
                            acc.virtual_config.dwords.remove("0038");
                        }
                    }
                    self.save_config();
                }
            }
            EngineAction::ResetAccountGraphicsDefaults(idx) => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    let name = acc.name.clone();
                    for &(k, v) in &[
                        ("0000", 6), // Mip mapping: Level 6 (best)
                        ("0001", 1920),
                        ("0002", 1080),
                        ("0003", 2048),
                        ("0004", 2048),
                        ("0011", 2), // Env anim: Smooth
                        ("0017", 1), // Bump mapping ON
                        ("0018", 2), // Texture: Uncompressed
                        ("0019", 1), // Maps: Uncompressed
                        ("0028", 0), // Gamma: +0.00 (0.0f)
                        ("0034", 3), // Borderless fullscreen
                        ("0040", 0), // Graphics stab: Off
                        ("0044", 1), // Keep aspect ratio: On
                    ] {
                        acc.virtual_config.dwords.insert(k.into(), v);
                    }
                    // Clear custom menu res & legacy mis-mapped keys written by earlier builds
                    for k in ["0037", "0038", "0020", "0030", "0031"] {
                        acc.virtual_config.dwords.remove(k);
                    }
                    self.save_config();
                    self.logs.info(
                        "graphics",
                        format!("Restored recommended virtual graphics defaults for '{name}'"),
                    );
                }
            }
            EngineAction::ResetAccountSoundDefaults(idx) => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    let name = acc.name.clone();
                    acc.reset_sound_and_interface_defaults();
                    self.save_config();
                    self.logs.info(
                        "sound",
                        format!("Restored recommended sound & interface defaults for '{name}'"),
                    );
                }
            }
            EngineAction::SetAccountPortrait { idx, portrait } => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    acc.portrait = portrait.filter(|s| !s.trim().is_empty());
                    self.save_config();
                }
            }
            EngineAction::SetAccountWindowMode { idx, mode } => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    // `0034` = window mode (0 = fullscreen, 1 = windowed, 3 = borderless)
                    acc.virtual_config.dwords.insert("0034".into(), mode);
                    self.save_config();
                }
            }
            EngineAction::SetAccountWindowPos { idx, pos } => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    acc.virtual_config.window_pos = pos;
                    let (rw, rh) = acc.virtual_config.window_size.unwrap_or((1920, 1080));
                    self.save_config();
                    if let Some((x, y)) = pos {
                        self.apply_window_rect_live(idx, x, y, rw, rh, false, false, false);
                    }
                }
            }
            EngineAction::SetAccountDword { idx, key, value } => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    // Background 3D resolution (`0003` width / `0004` height) must always stay paired.
                    if key == "0003" {
                        acc.virtual_config.dwords.insert("0004".into(), value);
                    }
                    acc.virtual_config.dwords.insert(key, value);
                    self.save_config();
                }
            }
            EngineAction::SetInstallWrapper { install_id, wrapper } => {
                self.stop_and_wait_idle_hosts_for_install(&install_id);
                let mut changed_wrapper = false;
                if let Some(inst) = self
                    .config
                    .installations
                    .iter_mut()
                    .find(|i| i.id == install_id)
                {
                    inst.wrapper = wrapper;
                    changed_wrapper = true;
                    self.logs.info(
                        "graphics",
                        format!("Wrapper for '{}' -> {}", inst.name, wrapper.label()),
                    );
                }
                if changed_wrapper {
                    self.save_config();
                    if wrapper == GraphicsWrapper::DgVoodoo2 {
                        self.maybe_auto_install_dgvoodoo();
                    }
                    #[cfg(not(test))]
                    if wrapper == GraphicsWrapper::XIris
                        && self.cached_xiris_installed
                        && self.xiris_update == XIrisUpdateState::Idle
                    {
                        self.dispatch(EngineAction::CheckXIrisUpdate);
                    }
                }
            }
            EngineAction::SetCustomGameDir(raw_path) => {
                match resolve_custom_game_dirs(&raw_path) {
                    Ok((ffxi_path, pol_path, region, wine_prefix)) => {
                        let ffxi_str = ffxi_path.to_string_lossy().into_owned();
                        let pol_str = pol_path.to_string_lossy().into_owned();
                        let default_wrapper = if cfg!(target_os = "windows") {
                            GraphicsWrapper::DgVoodoo2
                        } else {
                            GraphicsWrapper::DxvkD3d8
                        };
                        if let Some(existing) = self.config.installations.iter_mut().find(|i| {
                            i.ffxi_dir.eq_ignore_ascii_case(&ffxi_str)
                                || (!i.patch_locked
                                    && !std::path::Path::new(&i.ffxi_dir).is_dir())
                        }) {
                            existing.ffxi_dir = ffxi_str.clone();
                            existing.pol_dir = pol_str.clone();
                            existing.region = region;
                            if wine_prefix.is_some() {
                                existing.wine_prefix = wine_prefix;
                            }
                        } else {
                            let id = format!(
                                "custom-{}",
                                match region {
                                    Region::Us => "us",
                                    Region::Eu => "eu",
                                    Region::Jp => "jp",
                                }
                            );
                            let unique_id = if self.config.installations.iter().any(|i| i.id == id)
                            {
                                format!("{id}-{}", self.config.installations.len() + 1)
                            } else {
                                id
                            };
                            self.config.installations.insert(
                                0,
                                Installation {
                                    id: unique_id,
                                    name: format!("FINAL FANTASY XI ({})", region.label()),
                                    region,
                                    ffxi_dir: ffxi_str.clone(),
                                    pol_dir: pol_str.clone(),
                                    patch_locked: false,
                                    wrapper: default_wrapper,
                                    wine_prefix,
                                    proton_path: None,
                                },
                            );
                        }
                        let _ = rebind_placeholder_retail_accounts(&mut self.config, &self.logs);
                        self.install_versions = probe_install_versions(&self.config.installations);
                        self.game_compat = probe_game_compat_for_install(
                            &self.config.installations,
                            self.selected_install_id(),
                        );
                        let pol_dirs: Vec<&str> = self
                            .config
                            .installations
                            .iter()
                            .map(|i| i.pol_dir.as_str())
                            .collect();
                        self.pol_portrait_dir = discover_pol_portrait_dir(&pol_dirs);
                        self.pol_portrait_sheets = self
                            .pol_portrait_dir
                            .as_deref()
                            .map(list_pol_portrait_sheets)
                            .unwrap_or_default();
                        self.refresh_fs_probe_cache();
                        self.save_config();
                        self.spawn_retail_update_checks();
                        self.maybe_auto_install_dgvoodoo();
                        self.logs.info(
                            "discovery",
                            format!("Configured FFXI installation folder -> {ffxi_str} (POL: {pol_str})"),
                        );
                    }
                    Err(err) => {
                        self.logs.warn("discovery", err);
                    }
                }
            }
            EngineAction::SetInstallProtonPath { install_id, path } => {
                let normalized = normalize_proton_runner_override(path);
                if let Some(inst) = self
                    .config
                    .installations
                    .iter_mut()
                    .find(|i| i.id == install_id)
                {
                    let inst_name = inst.name.clone();
                    inst.proton_path = normalized.clone();
                    self.save_config();
                    self.refresh_fs_probe_cache();
                    self.logs.info(
                        "runner",
                        match normalized {
                            Some(p) => {
                                format!("Set custom Proton / Wine runner for '{inst_name}' -> {p}")
                            }
                            None => format!(
                                "Cleared custom Proton / Wine runner for '{inst_name}' (using auto-detection)"
                            ),
                        },
                    );
                }
            }
            EngineAction::ToggleAccountSound(idx) => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    // `0007` = sound enabled
                    let cur = acc.virtual_config.dwords.get("0007").copied().unwrap_or(1);
                    acc.virtual_config
                        .dwords
                        .insert("0007".into(), if cur == 0 { 1 } else { 0 });
                    self.save_config();
                }
            }
            EngineAction::ApplyPadPreset { idx, preset } => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    acc.virtual_config.pad_mode = Some(preset.pad_mode_string().into());
                    match preset.default_padsin() {
                        None => acc.virtual_config.pad_sin = None,
                        Some(default_sin) => {
                            // Preserve custom button bindings when switching between Xbox / Steam Deck
                            // presets, while upgrading missing or legacy DirectInput strings.
                            let parsed =
                                crate::gamepad::parse_padsin(acc.virtual_config.pad_sin.as_deref());
                            acc.virtual_config.pad_sin = Some(
                                if acc.virtual_config.pad_sin.is_some()
                                    && parsed != crate::gamepad::FFXI_XINPUT_DEFAULT_PADSIN
                                {
                                    crate::gamepad::format_padsin(&parsed)
                                } else {
                                    default_sin.to_string()
                                },
                            );
                        }
                    }
                    self.logs.info(
                        format!("pad::{}", acc.name),
                        format!("Applied Pad Config preset '{}'", preset.label()),
                    );
                    self.save_config();
                }
            }
            EngineAction::TogglePadModeBit { idx, bit } => {
                if bit < 6
                    && let Some(acc) = self.config.accounts.get_mut(idx) {
                        let mut flags = parse_pad_flags(acc.virtual_config.pad_mode.as_deref());
                        flags[bit] = !flags[bit];
                        acc.virtual_config.pad_mode = Some(format_pad_flags(flags));
                        self.save_config();
                    }
            }
            EngineAction::SetAccountPadButton { idx, slot, code } => {
                if crate::gamepad::FFXI_BINDABLE_BUTTON_SLOTS.contains(&slot)
                    && (code == -1 || (0..=15).contains(&code))
                    && let Some(acc) = self.config.accounts.get_mut(idx)
                {
                    let mut slots =
                        crate::gamepad::parse_padsin(acc.virtual_config.pad_sin.as_deref());
                    let prev = slots[slot];
                    slots[slot] = code;
                    let mut swapped_with: Option<usize> = None;
                    if code >= 0 {
                        for &other in crate::gamepad::FFXI_BINDABLE_BUTTON_SLOTS {
                            if other != slot && slots[other] == code {
                                slots[other] = prev;
                                swapped_with = Some(other);
                                break;
                            }
                        }
                    }
                    acc.virtual_config.pad_sin = Some(crate::gamepad::format_padsin(&slots));
                    if acc.virtual_config.pad_mode.is_none() {
                        acc.virtual_config.pad_mode =
                            Some(format_pad_flags(parse_pad_flags(None)));
                    }
                    let action_name = crate::gamepad::ffxi_slot_label(slot);
                    let msg = if code < 0 {
                        format!("Unbound {action_name}")
                    } else {
                        let (btn, _) = crate::gamepad::format_ffxi_code_for_family(code, false);
                        if let Some(other) = swapped_with {
                            format!(
                                "Bound {action_name} to {btn} (swapped with {})",
                                crate::gamepad::ffxi_slot_label(other)
                            )
                        } else {
                            format!("Bound {action_name} to {btn}")
                        }
                    };
                    self.logs.info(format!("pad::{}", acc.name), msg);
                    self.save_config();
                }
            }
            EngineAction::SwapAccountPadConfirmCancel(idx) => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    let mut slots =
                        crate::gamepad::parse_padsin(acc.virtual_config.pad_sin.as_deref());
                    slots.swap(7, 5);
                    acc.virtual_config.pad_sin = Some(crate::gamepad::format_padsin(&slots));
                    if acc.virtual_config.pad_mode.is_none() {
                        acc.virtual_config.pad_mode =
                            Some(format_pad_flags(parse_pad_flags(None)));
                    }
                    self.logs.info(
                        format!("pad::{}", acc.name),
                        "Swapped Confirm and Cancel controller buttons",
                    );
                    self.save_config();
                }
            }
            EngineAction::ResetAccountPadBindings(idx) => {
                if let Some(acc) = self.config.accounts.get_mut(idx) {
                    acc.virtual_config.pad_sin =
                        Some(crate::gamepad::FFXI_XINPUT_DEFAULT_PADSIN_STR.into());
                    self.logs.info(
                        format!("pad::{}", acc.name),
                        "Reset FFXI controller bindings to XInput defaults",
                    );
                    self.save_config();
                }
            }
            EngineAction::MoveAccount { from, to } => {
                let len = self.config.accounts.len();
                if from < len && to < len && from != to {
                    let item = self.config.accounts.remove(from);
                    self.config.accounts.insert(to, item);
                    self.selected_account = to;
                    self.save_config();
                }
            }
            EngineAction::RemoveAccount(idx) => {
                if idx < self.config.accounts.len() {
                    let removed = self.config.accounts.remove(idx);
                    if self.supervisor.has_host(&removed.id) {
                        let _ = self.supervisor.send(&removed.id, HostCommand::SignOut);
                    }
                    self.sessions.remove(&removed.id);
                    if self.selected_account >= self.config.accounts.len() && !self.config.accounts.is_empty() {
                        self.selected_account = self.config.accounts.len() - 1;
                    }
                    self.logs
                        .info("accounts", format!("Removed account '{}'", removed.name));
                    self.save_config();
                }
            }
            EngineAction::CyclePickedHook => {
                let next = self
                    .config
                    .accounts
                    .iter()
                    .find(|a| a.checked)
                    .map(|a| next_hook(a.hook))
                    .unwrap_or(HookLayer::Windower4);
                for acc in &mut self.config.accounts {
                    if acc.checked {
                        acc.hook = next;
                    }
                }
                self.save_config();
            }
            EngineAction::LaunchPicked => {
                let indices: Vec<usize> = self
                    .config
                    .accounts
                    .iter()
                    .enumerate()
                    .filter(|(_, a)| a.checked)
                    .map(|(i, _)| i)
                    .collect();
                self.request_launch_indices(indices);
            }
            EngineAction::LaunchAll => {
                let indices: Vec<usize> = (0..self.config.accounts.len()).collect();
                self.request_launch_indices(indices);
            }
            EngineAction::LaunchOne(idx) => {
                self.request_launch_indices(vec![idx]);
            }
            EngineAction::PreSignInOne(idx) => {
                self.pre_sign_in_index(idx);
            }
            EngineAction::SignOutOne(idx) => {
                self.sign_out_index(idx);
            }
            EngineAction::SignOutAllSignedIn => {
                let signed_indices: Vec<usize> = self
                    .config
                    .accounts
                    .iter()
                    .enumerate()
                    .filter(|(_, a)| {
                        self.sessions
                            .get(&a.id)
                            .is_some_and(|s| s.signed_in || s.lamp == AccountLamp::SignedIn)
                    })
                    .map(|(i, _)| i)
                    .collect();
                for idx in signed_indices {
                    self.sign_out_index(idx);
                }
            }
            EngineAction::ShutdownOne(idx) => {
                self.shutdown_index(idx);
            }
            EngineAction::SubmitOtp { idx, code } => {
                if let Some(acc) = self.config.accounts.get(idx) {
                    let _ = self
                        .supervisor
                        .send(&acc.id, HostCommand::SubmitOtp { code });
                }
            }
            EngineAction::FocusAccount(idx) => {
                if let Some(acc) = self.config.accounts.get(idx) {
                    allow_foreground_handoff();
                    let was_hidden = self
                        .sessions
                        .get(&acc.id)
                        .is_some_and(|s| s.telemetry.window_hidden)
                        || matches!(acc.eco, EcoMode::Ghost { .. });
                    let live_title = self
                        .sessions
                        .get(&acc.id)
                        .and_then(|s| s.telemetry.window_title.clone());
                    if let Some(s) = self.sessions.get_mut(&acc.id) {
                        s.last_pushed_focus = None;
                    }
                    let _ = self.supervisor.send(&acc.id, HostCommand::FocusWindow);
                    if let Some(comp) = self
                        .linux_compositor
                        .filter(|c| c.is_tiling_wayland())
                    {
                        let acc_name = acc.name.clone();
                        let acc_names: Vec<String> =
                            self.config.accounts.iter().map(|a| a.name.clone()).collect();
                        let slot = self.visible_live_wayland_slot(idx);
                        if was_hidden && self.config.settings.restore_windows_on_launch {
                            self.pending_wayland_arranges.retain(|&(i, _)| i != idx);
                            self.pending_wayland_arranges
                                .push((idx, Instant::now() + Duration::from_millis(180)));
                        }
                        std::thread::spawn(move || {
                            let refs: Vec<&str> = acc_names.iter().map(String::as_str).collect();
                            // When summoning a hidden Ghost window on Wayland, wait briefly for
                            // Wine/XWayland to finish re-mapping the X11 surface before focusing.
                            if was_hidden {
                                std::thread::sleep(Duration::from_millis(60));
                            }
                            let attempts = if was_hidden { 10 } else { 2 };
                            for attempt in 0..attempts {
                                if focus_linux_compositor_window(
                                    comp,
                                    &acc_name,
                                    live_title.as_deref(),
                                    &refs,
                                    slot,
                                ) {
                                    break;
                                }
                                if attempt + 1 < attempts {
                                    std::thread::sleep(Duration::from_millis(80));
                                }
                            }
                        });
                    }
                    self.selected_account = idx;
                }
            }
            EngineAction::AutoTileRunning => {
                self.auto_tile_running();
            }
            EngineAction::ShutdownPicked => {
                let picked_running: Vec<usize> = self
                    .running_account_indices()
                    .into_iter()
                    .filter(|&idx| self.config.accounts.get(idx).is_some_and(|a| a.checked))
                    .collect();
                for idx in picked_running {
                    self.shutdown_index(idx);
                }
            }
            EngineAction::ShutdownRunning => {
                let running = self.running_account_indices();
                for idx in running {
                    self.shutdown_index(idx);
                }
            }
            EngineAction::RelaunchCrashed(account_id) => {
                self.pending_crash_relaunches.remove(&account_id);
                self.crashed.retain(|c| c.account_id != account_id);
                if let Some(idx) = self.config.accounts.iter().position(|a| a.id == account_id) {
                    self.launch_index(idx);
                }
            }
            EngineAction::CancelScheduledRelaunch(account_id) => {
                if self.pending_crash_relaunches.remove(&account_id).is_some() {
                    if let Some(entry) = self
                        .crashed
                        .iter_mut()
                        .find(|c| c.account_id == account_id)
                    {
                        entry.relaunch_in_secs = None;
                    }
                    let label = self
                        .config
                        .accounts
                        .iter()
                        .find(|a| a.id == account_id)
                        .map(|a| a.name.as_str())
                        .unwrap_or(&account_id);
                    self.logs.info(
                        "recovery",
                        format!("Cancelled automatic relaunch for '{label}'"),
                    );
                }
            }
            EngineAction::DismissCrash(account_id) => {
                self.pending_crash_relaunches.remove(&account_id);
                self.crashed.retain(|c| c.account_id != account_id);
            }
            EngineAction::CreateBackupNow => {
                let (ffxi_dirs, hook_dirs, keep) = self.backup_targets();
                match create_backup(&self.data_dir, &ffxi_dirs, &hook_dirs, "Manual", keep) {
                    Ok(rec) => {
                        self.logs.info(
                            "backups",
                            format!(
                                "Created backup {} ({} files, {})",
                                rec.timestamp,
                                rec.file_count,
                                rec.size_label()
                            ),
                        );
                        self.backups = list_backups(&self.data_dir);
                    }
                    Err(err) => self.logs.error("backups", format!("Backup failed: {err}")),
                }
            }
            EngineAction::RestoreBackup(backup_id) => {
                let (ffxi_dirs, hook_dirs, keep) = self.backup_targets();
                match restore_backup(&self.data_dir, &backup_id, &ffxi_dirs, &hook_dirs, keep) {
                    Ok(count) => {
                        self.logs.info(
                            "backups",
                            format!("Restored {count} file(s) from backup '{backup_id}' (current files backed up first)"),
                        );
                        self.backups = list_backups(&self.data_dir);
                        self.refresh_fs_probe_cache();
                    }
                    Err(err) => self.logs.error("backups", format!("Restore failed: {err}")),
                }
            }
            EngineAction::AddAccount(profile) => {
                self.logs
                    .info("accounts", format!("Added account '{}'", profile.name));
                self.config.accounts.push(*profile);
                self.selected_account = self.config.accounts.len().saturating_sub(1);
                self.save_config();
            }
            EngineAction::AddStarterRetailAccount => {
                let id = self.unique_account_id("acct");
                let n = self.config.accounts.len() + 1;
                let default_inst = self
                    .config
                    .installations
                    .iter()
                    .find(|i| !i.patch_locked)
                    .or_else(|| self.config.installations.first())
                    .map(|i| (i.id.clone(), i.region))
                    .unwrap_or_else(|| ("retail-us".into(), Region::Us));
                let default_hook = if self.discovered.windower_hook_dll.is_some()
                    || self.config.settings.windower_path.is_some()
                {
                    HookLayer::Windower4
                } else if self.discovered.ashita_dll.is_some()
                    || self.config.settings.ashita_path.is_some()
                {
                    HookLayer::Ashita4
                } else {
                    HookLayer::Vanilla
                };
                let profile = AccountProfile {
                    id,
                    name: format!("Character {n}"),
                    pol_id: String::new(),
                    install_id: default_inst.0,
                    target: ServerTarget::Retail {
                        region: default_inst.1,
                    },
                    hook: default_hook,
                    eco: if n == 1 {
                        EcoMode::Full
                    } else {
                        EcoMode::default_zero_gpu()
                    },
                    checked: true,
                    auto_login_slot: Some(1),
                    pre_sign_in: None,
                    prevent_idle_priority: true,
                    block_unfocused_pad: n > 1,
                    playtime_secs: 0,
                    sessions_count: 0,
                    last_played: None,
                    mute_in_background: n > 1,
                    virtual_config: VirtualGameConfig::default(),
                    windower_profile: None,
                    ashita_ini: None,
                    portrait: None,
                };
                self.dispatch(EngineAction::AddAccount(Box::new(profile)));
            }
            EngineAction::AddStarterPrivateAccount => {
                let id = self.unique_account_id("lsb");
                let n = self.config.accounts.len() + 1;
                let profile = AccountProfile {
                    id,
                    name: format!("Adventurer {n}"),
                    pol_id: String::new(),
                    install_id: "lsb-private".into(),
                    target: ServerTarget::LandSandBoat {
                        name: "LandSandBoat".into(),
                        host: "127.0.0.1".into(),
                        auth_port: 54231,
                        data_port: 54230,
                        view_port: 54001,
                        tls: true,
                        hairpin: false,
                        fingerprint_sha256: None,
                    },
                    hook: HookLayer::Ashita4,
                    eco: EcoMode::default_zero_gpu(),
                    checked: false,
                    auto_login_slot: Some(1),
                    pre_sign_in: None,
                    prevent_idle_priority: true,
                    block_unfocused_pad: true,
                    playtime_secs: 0,
                    sessions_count: 0,
                    last_played: None,
                    mute_in_background: n > 1,
                    virtual_config: VirtualGameConfig::default(),
                    windower_profile: None,
                    ashita_ini: None,
                    portrait: None,
                };
                self.dispatch(EngineAction::AddAccount(Box::new(profile)));
            }
            EngineAction::VerifyInstall(inst_id) => {
                if self.update_job.as_ref().is_some_and(|j| j.active) {
                    self.logs.warn("updater", "A verification job is already running");
                    return;
                }
                if let Some(inst) = self
                    .config
                    .installations
                    .iter()
                    .find(|i| i.id == inst_id)
                    .cloned()
                {
                    if inst.patch_locked {
                        self.logs.warn(
                            "updater",
                            format!("Blocked verification on patch-locked install '{}'", inst.name),
                        );
                        return;
                    }
                    self.update_cancel
                        .store(false, std::sync::atomic::Ordering::Release);
                    let cancel = std::sync::Arc::clone(&self.update_cancel);
                    let tx = self.update_tx.clone();
                    let logs = self.logs.clone();
                    self.logs
                        .info("updater", format!("Starting parallel Retail file check for '{}'", inst.name));
                    std::thread::Builder::new()
                        .name("crystal-updater".into())
                        .spawn(move || {
                            if let Err(err) = run_parallel_retail_verify(&inst, cancel, tx) {
                                match err {
                                    UpdaterError::PatchLocked(name) => logs.warn(
                                        "updater",
                                        format!("Blocked verification on patch-locked install '{name}'"),
                                    ),
                                    other => logs.error("updater", format!("Verify failed: {other}")),
                                }
                            }
                        })
                        .ok();
                }
            }
            EngineAction::CheckRetailUpdates => {
                self.spawn_retail_update_checks();
            }
            EngineAction::UpdateInstall {
                install_id,
                launch_after,
            } => {
                self.start_retail_update(install_id, launch_after);
            }
            EngineAction::CancelUpdateJob => {
                self.update_cancel
                    .store(true, std::sync::atomic::Ordering::Release);
                let queued: Vec<usize> = self
                    .pending_launch_after_update
                    .drain()
                    .flat_map(|(_, v)| v)
                    .collect();
                self.reset_updating_sessions(&queued);
                self.logs.info("updater", "Cancelling active update / verification job...");
            }
            EngineAction::SyncPlatformDisplays(displays) => {
                if !displays.is_empty() {
                    #[cfg(target_os = "windows")]
                    let is_synthetic_fallback = self.monitors.is_empty();
                    #[cfg(not(target_os = "windows"))]
                    let is_synthetic_fallback = self.monitors.is_empty()
                        || (self.monitors.len() == 1 && self.monitors[0].output_name.is_none());
                    if is_synthetic_fallback || displays.len() > self.monitors.len() {
                        self.monitors = displays;
                        self.logs.info(
                            "display",
                            format!(
                                "Synced {} display(s) from windowing platform",
                                self.monitors.len()
                            ),
                        );
                    }
                }
            }
            EngineAction::RefreshMonitors => {
                self.linux_compositor = detect_linux_compositor();
                self.monitors = discover_monitors();
                self.logs.info(
                    "display",
                    format!("Refreshed monitor topology ({} display(s))", self.monitors.len()),
                );
            }
            EngineAction::SetInstallerRegion(region) => {
                self.installer_region = region;
                self.refresh_installer_status();
            }
            EngineAction::SetInstallerDir(dir) => {
                self.config.settings.installer_dir = dir
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                self.save_config();
                self.refresh_installer_status();
                self.refresh_fs_probe_cache();
                self.logs.info(
                    "installer",
                    format!(
                        "Installer folder set to {}",
                        self.installer_status.installer_dir.display()
                    ),
                );
            }
            EngineAction::SetInstallPrefixDir(dir) => {
                self.config.settings.install_prefix_dir = dir
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                self.save_config();
                self.refresh_installer_status();
                self.refresh_fs_probe_cache();
                if let Some(ref pfx) = self.installer_status.linux_prefix {
                    self.logs
                        .info("installer", format!("Install folder set to {}", pfx.display()));
                }
                if self.config.settings.install_prefix_dir.is_some() {
                    self.dispatch(EngineAction::DiscoverInstalls);
                }
            }
            EngineAction::StartDownloadOfficialInstaller => {
                let region = self.installer_region;
                let custom_dir = self.config.settings.installer_dir.clone();
                self.spawn_installer_job(
                    "crystal-installer-dl",
                    format!("Starting official FFXI {} installer download", region.label()),
                    5,
                    "Download paused",
                    "Download failed",
                    move |cancel, tx| {
                        run_download_official_installer(region, custom_dir.as_deref(), cancel, tx)
                    },
                );
            }
            EngineAction::StartExtractOfficialInstaller => {
                let region = self.installer_region;
                let custom_dir = self.config.settings.installer_dir.clone();
                let custom_prefix = self.config.settings.install_prefix_dir.clone();
                self.spawn_installer_job(
                    "crystal-installer-extract",
                    format!("Extracting official FFXI {} installer archive", region.label()),
                    1,
                    "Extraction cancelled",
                    "Extraction failed",
                    move |cancel, tx| {
                        run_extract_official_installer(
                            region,
                            custom_dir.as_deref(),
                            custom_prefix.as_deref(),
                            cancel,
                            tx,
                        )
                    },
                );
            }
            EngineAction::StartRunOfficialSetup => {
                let region = self.installer_region;
                let custom_dir = self.config.settings.installer_dir.clone();
                let custom_prefix = self.config.settings.install_prefix_dir.clone();
                self.spawn_installer_job(
                    "crystal-installer-setup",
                    format!("Launching official FFXI {} setup wizard", region.label()),
                    1,
                    "Setup launch failed",
                    "Setup launch failed",
                    move |cancel, tx| {
                        run_official_setup(
                            region,
                            custom_dir.as_deref(),
                            custom_prefix.as_deref(),
                            cancel,
                            tx,
                        )
                    },
                );
            }
            EngineAction::CancelInstallJob => {
                self.install_cancel
                    .store(true, std::sync::atomic::Ordering::Release);
                self.logs
                    .info("installer", "Pausing/cancelling official installer task...");
            }
            EngineAction::InstallWindower4 => {
                let (prefix, _) = self.primary_wine_prefix_and_proton();
                let dest_dir = resolve_windower_install_dir(prefix.as_deref(), &self.data_dir);
                let detail = format!("Target: {}", dest_dir.display());
                let log_msg = format!(
                    "Downloading official Windower.exe from windower.net into {}",
                    dest_dir.display()
                );
                self.spawn_tool_job(
                    "Windower 4",
                    "crystal-windower-install",
                    2,
                    "Starting Windower 4 download…",
                    detail,
                    log_msg,
                    "Download cancelled",
                    "Windower 4 download failed",
                    move |cancel, tx| run_download_windower4(&dest_dir, cancel, tx),
                );
            }
            EngineAction::InstallWindowerLinuxDeps => {
                if self.tool_install_job.as_ref().is_some_and(|j| j.active) {
                    self.logs
                        .warn("tools", "A launch-tool task is already running");
                    return;
                }
                let (wine_prefix, proton_path) = self.primary_wine_prefix_and_proton();
                let Some(prefix_str) = wine_prefix else {
                    self.logs.warn(
                        "tools",
                        "No Linux Wine/Proton prefix found — install or detect FFXI first",
                    );
                    self.tool_install_job = Some(tool_progress(
                        "Windower 4",
                        false,
                        0,
                        "No Linux Wine prefix configured",
                        "Install or detect your FFXI prefix first, then install Linux deps.",
                    ));
                    return;
                };

                // Never interrupt an active in-game FFXI session; stop idle pre-sign-in
                // hosts first so `winetricks dotnet48` does not collide with an active wineserver.
                let any_in_game = self.sessions.values().any(|s| {
                    matches!(
                        s.lamp,
                        AccountLamp::Game | AccountLamp::Working | AccountLamp::Code
                    )
                });
                if any_in_game {
                    self.logs.warn(
                        "tools",
                        "Close active FFXI sessions before installing .NET 4.8 into the Wine prefix",
                    );
                    self.tool_install_job = Some(tool_progress(
                        "Windower 4",
                        false,
                        0,
                        "Close running FFXI sessions first",
                        "Installing .NET 4.8 updates the Wine prefix registry and requires FFXI to be closed.",
                    ));
                    return;
                }

                let mut stopped_idle_hosts = false;
                if self.supervisor.active_count() > 0 {
                    let idle_ids: Vec<String> = self
                        .config
                        .accounts
                        .iter()
                        .filter(|a| self.supervisor.has_host(&a.id))
                        .map(|a| a.id.clone())
                        .collect();
                    for id in idle_ids {
                        let _ = self.supervisor.send(&id, HostCommand::Shutdown);
                        if let Some(sess) = self.sessions.get_mut(&id) {
                            sess.shutdown_requested = true;
                            sess.parked = false;
                            sess.signed_in = false;
                        }
                        stopped_idle_hosts = true;
                    }
                    if stopped_idle_hosts {
                        self.logs.info(
                            "tools",
                            "Stopping idle pre-sign-in host so winetricks can install .NET 4.8 cleanly",
                        );
                    }
                }

                let logs = self.logs.clone();
                let prefix_path = PathBuf::from(&prefix_str);
                let detail = format!("Prefix: {}", prefix_path.display());
                let log_msg = format!(
                    "Installing Linux Windower 4 deps (dotnet48, gdiplus, corefonts) in {}",
                    prefix_path.display()
                );
                self.spawn_tool_job(
                    "Windower 4",
                    "crystal-windower-deps",
                    2,
                    "Preparing Linux Windower deps (.NET 4.8)…",
                    detail,
                    log_msg,
                    "Linux deps install cancelled",
                    "Linux deps install failed",
                    move |cancel, tx| {
                        if stopped_idle_hosts {
                            std::thread::sleep(Duration::from_millis(1500));
                        }
                        run_install_windower_linux_deps(
                            &prefix_path,
                            proton_path.as_deref(),
                            false,
                            cancel,
                            logs,
                            tx,
                        )
                    },
                );
            }
            EngineAction::RunWindowerSetup => {
                if self.tool_install_job.as_ref().is_some_and(|j| j.active) {
                    self.logs
                        .warn("tools", "A launch-tool task is already running");
                    return;
                }
                let Some(windower_exe) = self.find_windower_exe() else {
                    self.logs.warn(
                        "tools",
                        "Windower.exe not found yet — download Windower 4 first",
                    );
                    return;
                };
                let (wine_prefix, proton_path) = self.primary_wine_prefix_and_proton();
                let existing_prefix_active = self.supervisor.active_count() > 0;
                let logs = self.logs.clone();
                let detail = windower_exe.display().to_string();
                let log_msg = format!(
                    "Launching Windower 4 updater ({}, runinprefix={existing_prefix_active})",
                    windower_exe.display()
                );
                self.spawn_tool_job(
                    "Windower 4",
                    "crystal-windower-run",
                    50,
                    "Launching Windower.exe…",
                    detail,
                    log_msg,
                    "Windower updater cancelled",
                    "Could not launch Windower.exe",
                    move |cancel, tx| {
                        run_windower4_bootstrapper(
                            &windower_exe,
                            wine_prefix.as_deref(),
                            proton_path.as_deref(),
                            existing_prefix_active,
                            cancel,
                            logs,
                            tx,
                        )
                    },
                );
            }
            EngineAction::InstallAshitaV4 => {
                let (prefix, _) = self.primary_wine_prefix_and_proton();
                let dest_dir = resolve_ashita_install_dir(prefix.as_deref(), &self.data_dir);
                let detail = format!("Target: {}", dest_dir.display());
                let log_msg = format!(
                    "Installing official Ashita v4 from github.com/AshitaXI/Ashita-v4beta into {}",
                    dest_dir.display()
                );
                self.spawn_tool_job(
                    "Ashita v4",
                    "crystal-ashita-install",
                    2,
                    "Starting Ashita v4 download…",
                    detail,
                    log_msg,
                    "Download cancelled",
                    "Ashita v4 install failed",
                    move |cancel, tx| run_install_ashita_v4(&dest_dir, cancel, tx),
                );
            }
            EngineAction::CancelToolInstall => {
                self.tool_install_cancel
                    .store(true, std::sync::atomic::Ordering::Release);
                self.logs.info("tools", "Cancelling launch-tool task...");
            }
            EngineAction::ExportLogs => {
                self.logs.flush();
                let _ = std::fs::create_dir_all(&self.data_dir);
                let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
                let path = self.data_dir.join(format!("crystal-diagnostics-{stamp}.log"));
                let sensitive = self.collect_sensitive_tokens();
                match crate::util::write_private_atomic(
                    &path,
                    self.logs.export_sanitized_text(&sensitive).as_bytes(),
                ) {
                    Ok(()) => self.logs.info(
                        "logs",
                        format!("Exported sanitized diagnostics to {}", path.display()),
                    ),
                    Err(err) => self
                        .logs
                        .error("logs", format!("Diagnostic export failed: {err}")),
                }
            }
            EngineAction::OpenLogsFolder => {
                self.logs.flush();
                ensure_and_open_dir(&self.data_dir);
            }
            EngineAction::SocialSelectAccount(account_id) => {
                self.social_account_id = Some(account_id.clone());
                if self.social_state.is_authenticated()
                    && self.social_state.account_id() != Some(account_id.as_str())
                {
                    self.start_social_sign_in(&account_id, None);
                }
            }
            EngineAction::SocialSignIn { account_id, otp } => {
                self.social_account_id = Some(account_id.clone());
                self.start_social_sign_in(&account_id, otp);
            }
            EngineAction::SocialSignOut => {
                self.social_state = PolSocialState::SignedOut;
                self.logs.info("pol", "Signed out of PlayOnline social session");
            }
            EngineAction::SocialRefresh => {
                if let Some(acc_id) = self
                    .social_state
                    .account_id()
                    .map(str::to_string)
                    .or_else(|| self.social_account_id.clone())
                {
                    if self.supervisor.has_host(&acc_id) {
                        let _ = self.supervisor.send(&acc_id, HostCommand::ReadFriendRoster);
                    }
                    self.start_social_sign_in(&acc_id, None);
                }
            }
            EngineAction::SocialSetPresence(mode) => {
                self.social_store.presence = mode;
                self.save_social_store();
                self.logs
                    .info("pol", format!("PlayOnline presence set to {}", mode.label()));
            }
            EngineAction::SocialToggleApplyGroups => {
                self.social_store.apply_to_groups = !self.social_store.apply_to_groups;
                self.save_social_store();
            }
            EngineAction::SocialCycleAutoAway => {
                self.social_store.auto_away_mins = match self.social_store.auto_away_mins {
                    0 => 5,
                    5 => 10,
                    10 => 15,
                    15 => 30,
                    _ => 0,
                };
                self.save_social_store();
            }
            EngineAction::SocialAddFriend(handle) => {
                if !self.social_state.is_in_game_locked() && self.social_store.add_friend(&handle) {
                    self.save_social_store();
                    self.logs.info(
                        "pol",
                        format!("Added '{}' to PlayOnline friend list", handle.trim()),
                    );
                }
            }
            EngineAction::SocialRemoveFriend(friend_id) => {
                if !self.social_state.is_in_game_locked()
                    && let Some(removed) = self.social_store.remove_friend(&friend_id)
                {
                    self.save_social_store();
                    self.logs.info(
                        "pol",
                        format!("Removed '{removed}' from PlayOnline friends"),
                    );
                }
            }
            EngineAction::SocialBlockFriend(friend_id) => {
                if !self.social_state.is_in_game_locked()
                    && let Some(handle) = self.social_store.block_friend(&friend_id)
                {
                    self.save_social_store();
                    self.logs
                        .info("pol", format!("Blocked PlayOnline user '{handle}'"));
                }
            }
            EngineAction::SocialUnblock(blocked_id) => {
                if !self.social_state.is_in_game_locked()
                    && let Some(handle) = self.social_store.unblock_user(&blocked_id)
                {
                    self.save_social_store();
                    self.logs
                        .info("pol", format!("Unblocked PlayOnline user '{handle}'"));
                }
            }
            EngineAction::SocialSendMessage {
                peer_handle,
                subject,
                body,
            } => {
                let real_peer = self.resolve_social_peer_handle(&peer_handle);
                if !self.social_state.is_in_game_locked()
                    && self
                        .social_store
                        .send_message(&real_peer, &subject, &body)
                        .is_some()
                {
                    self.save_social_store();
                    self.logs.info(
                        "pol",
                        format!("Sent PlayOnline message to '{}'", real_peer.trim()),
                    );
                }
            }
            EngineAction::SocialMarkThreadRead(peer_handle) => {
                let real_peer = self.resolve_social_peer_handle(&peer_handle);
                self.social_store.mark_thread_read(&real_peer);
                self.save_social_store();
            }
            EngineAction::SocialMarkMailRead(mail_id) => {
                self.social_store.mark_mail_read(&mail_id);
                self.save_social_store();
            }
            EngineAction::SocialSetMailFolder { mail_id, folder } => {
                if self.social_store.set_mail_folder(&mail_id, folder) {
                    self.save_social_store();
                }
            }
            EngineAction::SocialDeleteMail(mail_id) => {
                if self.social_store.delete_mail(&mail_id) {
                    self.save_social_store();
                }
            }
            EngineAction::SetLanguage(lang) => {
                self.config.settings.language = lang;
                lang.activate();
                self.save_config();
            }
            EngineAction::ToggleCloseToTray => {
                self.config.settings.close_to_tray = !self.config.settings.close_to_tray;
                if !self.config.settings.close_to_tray {
                    windows_desktop::clear_tray();
                }
                self.save_config();
            }
            EngineAction::ToggleStartWithWindows => {
                let target = !self.config.settings.start_with_windows;
                match windows_desktop::set_start_with_windows(target) {
                    Ok(()) => {
                        self.config.settings.start_with_windows = target;
                        self.save_config();
                    }
                    Err(err) => self
                        .logs
                        .error("desktop", format!("Failed to update Windows startup: {err}")),
                }
            }
            EngineAction::AddCompanionProgram(path) => {
                match companion::validate_executable(&path) {
                    Ok(clean) => {
                        if !self
                            .config
                            .settings
                            .companion_programs
                            .iter()
                            .any(|p| p.path == clean)
                        {
                            self.config.settings.companion_programs.push(CompanionProgram {
                                path: clean,
                                arguments: String::new(),
                                enabled: true,
                            });
                            self.save_config();
                        }
                    }
                    Err(err) => self.logs.warn("companions", err),
                }
            }
            EngineAction::RemoveCompanionProgram(path) => {
                let before = self.config.settings.companion_programs.len();
                self.config
                    .settings
                    .companion_programs
                    .retain(|p| p.path != path);
                if self.config.settings.companion_programs.len() != before {
                    self.save_config();
                }
            }
            EngineAction::ToggleCompanionProgram(path) => {
                if let Some(item) = self
                    .config
                    .settings
                    .companion_programs
                    .iter_mut()
                    .find(|p| p.path == path)
                {
                    item.enabled = !item.enabled;
                    self.save_config();
                }
            }
            EngineAction::SaveCompanionArguments { path, arguments } => {
                let trimmed = arguments.trim();
                if let Err(err) = companion::validate_arguments(trimmed) {
                    self.logs.warn("companions", err);
                    return;
                }
                if let Some(item) = self
                    .config
                    .settings
                    .companion_programs
                    .iter_mut()
                    .find(|p| p.path == path)
                {
                    item.arguments = trimmed.to_string();
                    self.save_config();
                }
            }
            EngineAction::RestorePreviousLayout => {
                if self.layout_undo_saved.is_empty() {
                    return;
                }
                let saved = std::mem::take(&mut self.layout_undo_saved);
                for (acc_id, pos, size) in saved {
                    if let Some(acc) = self.config.accounts.iter_mut().find(|a| a.id == acc_id) {
                        acc.virtual_config.window_pos = pos;
                        acc.virtual_config.window_size = size;
                    }
                    let _ = self
                        .supervisor
                        .send(&acc_id, HostCommand::RestoreWindowPlacement);
                }
                self.save_config();
                self.logs.info("layout", "Restored previous window layout");
            }
            EngineAction::UnlockVault => match CredentialVault::load_or_default(&self.data_dir) {
                Ok(mut loaded) => {
                    for (id, creds) in self.vault.take_temporary() {
                        loaded.merge(id, creds);
                    }
                    self.vault = loaded;
                    if let Err(err) = self.vault.save(&self.data_dir) {
                        self.logs
                            .warn("vault", format!("Unlocked keyring, save warning: {err}"));
                    } else {
                        self.logs.info("vault", "Keyring unlocked and vault synchronized");
                    }
                }
                Err(err) => {
                    let msg = err.to_string();
                    self.vault.access_error = Some(msg.clone());
                    self.logs
                        .warn("vault", format!("Keyring still locked or unavailable: {msg}"));
                }
            },
            EngineAction::SaveGameSettingsBackup(idx) => {
                if let Some(acc) = self.config.accounts.get(idx) {
                    let snap = GameSettingsBackup::from_config(&acc.id, &acc.virtual_config);
                    match game_settings::save_backup(&self.data_dir, &snap) {
                        Ok(()) => {
                            self.logs.info(
                                "backups",
                                format!("Saved game settings snapshot for '{}'", acc.name),
                            );
                            self.game_settings_backups = game_settings::list_backups(&self.data_dir);
                        }
                        Err(err) => self
                            .logs
                            .error("backups", format!("Failed to save game settings: {err}")),
                    }
                }
            }
            EngineAction::RestoreGameSettingsBackup {
                account_idx,
                backup_id,
            } => {
                if let Some(backup) = self
                    .game_settings_backups
                    .iter()
                    .find(|b| b.id == backup_id)
                    .cloned()
                    && let Some(acc) = self.config.accounts.get_mut(account_idx)
                {
                    let name = acc.name.clone();
                    backup.restore_into(&mut acc.virtual_config);
                    self.save_config();
                    self.logs.info(
                        "backups",
                        format!("Restored game settings snapshot '{}' onto '{name}'", backup.timestamp),
                    );
                }
            }
            EngineAction::InstallDgVoodoo => {
                if self.dg_job.as_ref().is_some_and(|j| j.active) {
                    return;
                }
                let data_dir = self.data_dir.clone();
                let host_exe = self.supervisor.host_exe().to_path_buf();
                let tx = self.dg_job_tx.clone();
                self.dg_job = Some(DgVoodooProgress {
                    active: true,
                    step: "Starting dgVoodoo2 download…".into(),
                    percent: 2,
                    error: None,
                });
                self.logs
                    .info("graphics", "Downloading and verifying managed dgVoodoo2…");
                std::thread::Builder::new()
                    .name("crystal-dgvoodoo".into())
                    .spawn(move || {
                        let cancel = std::sync::atomic::AtomicBool::new(false);
                        let res = graphics::install_dgvoodoo_with_progress(
                            &data_dir,
                            &host_exe,
                            &cancel,
                            |step, pct| {
                                let _ = tx.send(DgVoodooProgress {
                                    active: true,
                                    step: step.into(),
                                    percent: pct,
                                    error: None,
                                });
                            },
                        );
                        match res {
                            Ok(dir) => {
                                let _ = tx.send(DgVoodooProgress {
                                    active: false,
                                    step: format!(
                                        "Installed verified dgVoodoo2 into {}",
                                        dir.display()
                                    ),
                                    percent: 100,
                                    error: None,
                                });
                            }
                            Err(err) => {
                                let _ = tx.send(DgVoodooProgress {
                                    active: false,
                                    step: "dgVoodoo2 install failed".into(),
                                    percent: 0,
                                    error: Some(err.to_string()),
                                });
                            }
                        }
                    })
                    .ok();
            }
            EngineAction::OpenDgVoodooCpl => {
                let dir = graphics::dgvoodoo_dir(&self.data_dir);
                let cpl = match graphics::verify_dgvoodoo_cpl(&self.data_dir) {
                    Ok(valid) => valid,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        self.logs.warn(
                            "graphics",
                            "Install dgVoodoo2 first before opening dgVoodooCpl.exe",
                        );
                        return;
                    }
                    Err(err) => {
                        self.logs.error(
                            "graphics",
                            format!(
                                "Blocked dgVoodooCpl.exe launch: {err} — reinstall dgVoodoo2 in Settings -> Graphics"
                            ),
                        );
                        return;
                    }
                };
                #[cfg(target_os = "windows")]
                {
                    match std::process::Command::new(&cpl).current_dir(&dir).spawn() {
                        Ok(_) => self.logs.info("graphics", "Launched dgVoodooCpl.exe"),
                        Err(err) => self
                            .logs
                            .error("graphics", format!("Failed to launch dgVoodooCpl.exe: {err}")),
                    }
                }
                #[cfg(not(target_os = "windows"))]
                {
                    let (pfx_s, proton) = self.primary_wine_prefix_and_proton();
                    let pfx = pfx_s.as_deref().map(std::path::Path::new);
                    let existing_active = self
                        .config
                        .installations
                        .iter()
                        .find(|i| i.wine_prefix == pfx_s)
                        .map(|i| self.supervisor.has_active_host_in_prefix(i))
                        .unwrap_or_else(|| self.supervisor.active_count() > 0);
                    match crate::runner::build_linux_compat_command(
                        &cpl,
                        pfx,
                        proton.as_deref(),
                        GraphicsWrapper::Native,
                        existing_active,
                    ) {
                        Ok(mut cmd) => {
                            cmd.current_dir(&dir);
                            match cmd.spawn() {
                                Ok(_) => self.logs.info("graphics", "Launched dgVoodooCpl.exe"),
                                Err(err) => self.logs.error(
                                    "graphics",
                                    format!("Failed to launch dgVoodooCpl.exe: {err}"),
                                ),
                            }
                        }
                        Err(err) => self.logs.error(
                            "graphics",
                            format!("Cannot launch dgVoodooCpl.exe via Wine/Proton: {err}"),
                        ),
                    }
                }
            }
            EngineAction::RemoveDgVoodoo => {
                if !self.stop_and_wait_idle_hosts_for_wrapper(GraphicsWrapper::DgVoodoo2, "dgVoodoo2") {
                    return;
                }
                match graphics::remove_dgvoodoo(&self.data_dir) {
                    Ok(()) => {
                        self.dg_job = None;
                        if !graphics::reshade_preset_staged(&self.data_dir) {
                            self.config.settings.reshade_preset_name = None;
                        }
                        self.refresh_fs_probe_cache();
                        self.save_config();
                        self.logs
                            .info("graphics", "Removed managed dgVoodoo2 wrapper folder");
                    }
                    Err(err) => self
                        .logs
                        .error("graphics", format!("Failed to remove dgVoodoo2: {err}")),
                }
            }
            EngineAction::OpenDgVoodooFolder => {
                ensure_and_open_dir(&graphics::dgvoodoo_dir(&self.data_dir));
            }
            EngineAction::SetDgVoodooConfig(path) => {
                match graphics::apply_dgvoodoo_config(&self.data_dir, path.as_deref()) {
                    Ok(()) => {
                        self.refresh_fs_probe_cache();
                        let msg = if path.is_some() {
                            "Applied custom dgVoodoo.conf to managed wrapper folder"
                        } else {
                            "Reset dgVoodoo.conf to Crystal defaults"
                        };
                        self.logs.info("graphics", msg);
                    }
                    Err(err) => self.logs.error("graphics", err.to_string()),
                }
            }
            EngineAction::CheckXIrisUpdate => {
                if self.xiris_update == XIrisUpdateState::Checking
                    || self.xiris_job.as_ref().is_some_and(|j| j.active)
                {
                    return;
                }
                let installed_ver = self.cached_xiris_version.clone();
                let tx = self.xiris_update_tx.clone();
                self.xiris_update = XIrisUpdateState::Checking;
                std::thread::Builder::new()
                    .name("crystal-xiris-check".into())
                    .spawn(move || match graphics::fetch_latest_xiris_release() {
                        Ok(latest) => {
                            let state = match installed_ver.as_deref() {
                                Some(cur) if !graphics::is_xiris_release_newer(cur, &latest.tag) => {
                                    XIrisUpdateState::UpToDate {
                                        version: cur.to_string(),
                                    }
                                }
                                _ => XIrisUpdateState::Available(latest),
                            };
                            let _ = tx.send(state);
                        }
                        Err(err) => {
                            let _ = tx.send(XIrisUpdateState::Failed(err.to_string()));
                        }
                    })
                    .ok();
            }
            EngineAction::InstallXIris => {
                if self.xiris_job.as_ref().is_some_and(|j| j.active) {
                    return;
                }
                let data_dir = self.data_dir.clone();
                let host_exe = self.supervisor.host_exe().to_path_buf();
                let target_release = match &self.xiris_update {
                    XIrisUpdateState::Available(rel) => Some(rel.clone()),
                    _ => None,
                };
                let windower_dir = self.resolved_windower_dir();
                let ashita_dir = self.resolved_ashita_dir();
                let tx = self.xiris_job_tx.clone();
                self.xiris_job = Some(DgVoodooProgress {
                    active: true,
                    step: "Starting XIris download…".into(),
                    percent: 2,
                    error: None,
                });
                self.logs.info(
                    "graphics",
                    "Downloading and verifying official XIris release from KraturLabs/XIris…",
                );
                std::thread::Builder::new()
                    .name("crystal-xiris".into())
                    .spawn(move || {
                        let cancel = std::sync::atomic::AtomicBool::new(false);
                        let res = graphics::install_xiris_with_progress(
                            &data_dir,
                            &host_exe,
                            target_release.as_ref(),
                            windower_dir.as_deref(),
                            ashita_dir.as_deref(),
                            &cancel,
                            |step, pct| {
                                let _ = tx.send((
                                    DgVoodooProgress {
                                        active: true,
                                        step: step.into(),
                                        percent: pct,
                                        error: None,
                                    },
                                    None,
                                ));
                            },
                        );
                        match res {
                            Ok(outcome) => {
                                let addon_note = if outcome.refreshed_addons.is_empty() {
                                    String::new()
                                } else {
                                    format!(
                                        " (auto-updated /xiris addon for {})",
                                        outcome.refreshed_addons.join(" & ")
                                    )
                                };
                                let _ = tx.send((
                                    DgVoodooProgress {
                                        active: false,
                                        step: format!(
                                            "Installed verified XIris {} into {}{addon_note}",
                                            outcome.version,
                                            outcome.dir.display()
                                        ),
                                        percent: 100,
                                        error: None,
                                    },
                                    Some(outcome.version),
                                ));
                            }
                            Err(err) => {
                                let _ = tx.send((
                                    DgVoodooProgress {
                                        active: false,
                                        step: "XIris install failed".into(),
                                        percent: 0,
                                        error: Some(err.to_string()),
                                    },
                                    None,
                                ));
                            }
                        }
                    })
                    .ok();
            }
            EngineAction::RemoveXIris => {
                if !self.stop_and_wait_idle_hosts_for_wrapper(GraphicsWrapper::XIris, "XIris") {
                    return;
                }
                match graphics::remove_xiris(&self.data_dir) {
                    Ok(()) => {
                        self.xiris_job = None;
                        self.xiris_update = XIrisUpdateState::Idle;
                        self.refresh_fs_probe_cache();
                        self.logs
                            .info("graphics", "Removed managed XIris wrapper binaries");
                    }
                    Err(err) => self
                        .logs
                        .error("graphics", format!("Failed to remove XIris: {err}")),
                }
            }
            EngineAction::OpenXIrisFolder => {
                ensure_and_open_dir(&graphics::xiris_dir(&self.data_dir));
            }
            EngineAction::InstallXIrisAddons => {
                let windower_dir = self.resolved_windower_dir();
                let ashita_dir = self.resolved_ashita_dir();
                match graphics::install_xiris_addons(
                    &self.data_dir,
                    windower_dir.as_deref(),
                    ashita_dir.as_deref(),
                ) {
                    Ok(targets) => {
                        self.refresh_fs_probe_cache();
                        self.logs.info(
                            "graphics",
                            format!("Installed XIris settings addon for {}", targets.join(" & ")),
                        );
                    }
                    Err(err) => self.logs.error("graphics", err.to_string()),
                }
            }
            EngineAction::SetReShadePreset(path) => {
                match graphics::apply_reshade_preset(&self.data_dir, &path) {
                    Ok(dst) => {
                        let label = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("CrystalPreset.ini")
                            .to_string();
                        self.config.settings.reshade_preset_name = Some(label.clone());
                        self.config.settings.reshade_enabled = true;
                        let _ = graphics::set_reshade_enabled(&self.data_dir, true);
                        self.save_config();
                        self.refresh_fs_probe_cache();
                        self.logs.info(
                            "graphics",
                            format!("Staged ReShade preset '{label}' to '{}'", dst.display()),
                        );
                    }
                    Err(err) => self.logs.error("graphics", err.to_string()),
                }
            }
            EngineAction::ToggleReShade => {
                let next = !self.config.settings.reshade_enabled;
                self.config.settings.reshade_enabled = next;
                if let Err(err) = graphics::set_reshade_enabled(&self.data_dir, next) {
                    self.logs.warn("graphics", format!("ReShade toggle note: {err}"));
                }
                self.save_config();
                self.refresh_fs_probe_cache();
                self.logs.info(
                    "graphics",
                    if next {
                        "Enabled ReShade overlay in managed wrapper folder"
                    } else {
                        "Disabled ReShade overlay in managed wrapper folder"
                    },
                );
            }
            EngineAction::SetWindowerPath(raw) => {
                let had_input = raw.as_deref().is_some_and(|s| !s.trim().is_empty());
                let resolved = resolve_custom_tool_path(raw, "Hook.dll", "windower.exe");
                if had_input && resolved.is_none() {
                    self.logs.warn(
                        "tools",
                        "Ignored custom Windower 4 path because neither Hook.dll nor Windower.exe was found there",
                    );
                    return;
                }
                self.config.settings.windower_path = resolved.clone();
                self.windower_profiles = discover_windower_profiles(
                    self.config.settings.windower_path.as_deref(),
                    self.discovered.windower_hook_dll.as_deref(),
                );
                self.save_config();
                self.refresh_fs_probe_cache();
                self.logs.info(
                    "tools",
                    match resolved {
                        Some(p) => format!("Set custom Windower 4 path -> {p}"),
                        None => "Cleared custom Windower 4 path (using auto-detection)".into(),
                    },
                );
            }
            EngineAction::SetAshitaPath(raw) => {
                let had_input = raw.as_deref().is_some_and(|s| !s.trim().is_empty());
                let resolved = resolve_custom_tool_path(raw, "Ashita.dll", "ashita-cli.exe");
                if had_input && resolved.is_none() {
                    self.logs.warn(
                        "tools",
                        "Ignored custom Ashita v4 path because neither Ashita.dll nor Ashita-cli.exe was found there",
                    );
                    return;
                }
                self.config.settings.ashita_path = resolved.clone();
                self.ashita_inis = discover_ashita_inis(
                    self.config.settings.ashita_path.as_deref(),
                    self.discovered.ashita_dll.as_deref(),
                );
                self.save_config();
                self.refresh_fs_probe_cache();
                self.logs.info(
                    "tools",
                    match resolved {
                        Some(p) => format!("Set custom Ashita v4 path -> {p}"),
                        None => "Cleared custom Ashita v4 path (using auto-detection)".into(),
                    },
                );
            }
            EngineAction::RepairInstall(inst_id) => {
                self.start_retail_job(inst_id, Vec::new(), true);
            }
            EngineAction::LookupMarketQuote { query, stack } => {
                let sid = ffxiah_server_id(&self.config.settings.ah_server) as u8;
                self.market_search_gen = self.market_search_gen.wrapping_add(1);
                let seq = self.market_search_gen;
                self.market_searching = true;
                let tx = self.market_tx.clone();
                std::thread::Builder::new()
                    .name("crystal-market".into())
                    .spawn(move || {
                        let _ = tx.send((seq, market::fetch_search_results(&query, sid, stack)));
                    })
                    .ok();
            }
            EngineAction::ClearMarketSearch => {
                self.market_search_gen = self.market_search_gen.wrapping_add(1);
                self.market_searching = false;
                self.market_search = None;
            }
            EngineAction::ReadHostFriendRoster(account_id) => {
                if let Err(err) = self
                    .supervisor
                    .send(&account_id, HostCommand::ReadFriendRoster)
                {
                    self.logs.warn(
                        "pol",
                        format!("Live host roster read unavailable for '{account_id}': {err}"),
                    );
                }
            }
            EngineAction::CheckLauncherUpdate => {
                if matches!(
                    self.release_update,
                    ReleaseUpdateState::Checking
                        | ReleaseUpdateState::Downloading { .. }
                        | ReleaseUpdateState::Applying { .. }
                ) {
                    return;
                }
                self.release_update = ReleaseUpdateState::Checking;
                let tx = self.release_tx.clone();
                std::thread::Builder::new()
                    .name("crystal-release-check".into())
                    .spawn(move || {
                        let next = match release::check_for_update() {
                            Ok(ReleaseCheck::Unpublished) => ReleaseUpdateState::Unpublished,
                            Ok(ReleaseCheck::Current) => ReleaseUpdateState::UpToDate,
                            Ok(ReleaseCheck::Available(rel)) => ReleaseUpdateState::Available(rel),
                            Err(msg) => ReleaseUpdateState::Failed(msg.to_string()),
                        };
                        let _ = tx.send(next);
                    })
                    .ok();
            }
            EngineAction::DownloadLauncherUpdate => {
                let ReleaseUpdateState::Available(rel) = self.release_update.clone() else {
                    return;
                };
                self.release_update = ReleaseUpdateState::Downloading {
                    version: rel.version.clone(),
                };
                let updates_dir = release::updates_dir(&self.data_dir);
                let tx = self.release_tx.clone();
                std::thread::Builder::new()
                    .name("crystal-release-dl".into())
                    .spawn(move || {
                        let sha256 = rel.sha256;
                        let next = match rel.download(&updates_dir) {
                            Ok(path) => ReleaseUpdateState::Downloaded {
                                version: rel.version,
                                path,
                                sha256,
                            },
                            Err(msg) => ReleaseUpdateState::Failed(msg.to_string()),
                        };
                        let _ = tx.send(next);
                    })
                    .ok();
            }
            EngineAction::ApplyLauncherUpdate => {
                let ReleaseUpdateState::Downloaded {
                    version,
                    path,
                    sha256,
                } = self.release_update.clone()
                else {
                    return;
                };
                self.release_update = ReleaseUpdateState::Applying { version };
                let updates_dir = release::updates_dir(&self.data_dir);
                let tx = self.release_apply_tx.clone();
                std::thread::Builder::new()
                    .name("crystal-release-apply".into())
                    .spawn(move || {
                        let res = release::start_apply_update(&path, &sha256, &updates_dir);
                        let _ = tx.send(res);
                    })
                    .ok();
            }
            EngineAction::SetAutoCheckUpdates(enabled) => {
                self.config.settings.auto_check_updates = enabled;
                self.save_config();
            }
            EngineAction::SetAutoInstallUpdates(enabled) => {
                self.config.settings.auto_install_updates = enabled;
                self.save_config();
                if enabled && matches!(self.release_update, ReleaseUpdateState::Available(_)) {
                    self.dispatch(EngineAction::DownloadLauncherUpdate);
                }
            }
            EngineAction::OpenUpdatesFolder => {
                ensure_and_open_dir(&release::updates_dir(&self.data_dir));
            }
        }
    }

    /// Produce a pure, UI-agnostic snapshot for any frontend to render.
    pub fn snapshot(&self) -> AppSnapshot {
        let masked = self.config.settings.privacy_mode;
        let sensitive = if masked {
            self.collect_sensitive_tokens()
        } else {
            Vec::new()
        };
        let scrub = |text: &str| {
            if masked {
                sanitize_log_text(text, &sensitive)
            } else {
                text.to_string()
            }
        };
        let accounts: Vec<AccountView> = self
            .config
            .accounts
            .iter()
            .enumerate()
            .map(|(index, acc)| {
                let session = self.sessions.get(&acc.id);
                let lamp = session.map(|s| s.lamp).unwrap_or(AccountLamp::Ready);
                let raw_status_text = session
                    .map(|s| s.status_text.clone())
                    .unwrap_or_else(|| "Ready".into());
                let status_text = if masked {
                    scrub(&raw_status_text)
                } else {
                    raw_status_text
                };
                let needs_otp = session.is_some_and(|s| s.needs_otp);
                let mut telemetry = session.map(|s| s.telemetry.clone()).unwrap_or_default();
                if masked && telemetry.window_title.is_some() {
                    telemetry.window_title = Some(format!("Account {}", index + 1));
                }

                let width = acc.virtual_config.dwords.get("0001").copied().unwrap_or(1920);
                let height = acc.virtual_config.dwords.get("0002").copied().unwrap_or(1080);
                let window_mode = acc.virtual_config.dwords.get("0034").copied().unwrap_or(3);
                let sound_enabled = acc.virtual_config.dwords.get("0007").copied().unwrap_or(1) != 0;
                let pad_flags = parse_pad_flags(acc.virtual_config.pad_mode.as_deref());
                let padsin = crate::gamepad::parse_padsin(acc.virtual_config.pad_sin.as_deref());

                let has_totp = self
                    .vault
                    .get(&acc.id)
                    .and_then(|c| c.totp_secret.as_ref())
                    .is_some_and(|s| !s.trim().is_empty());

                let session_elapsed_label = session
                    .and_then(|s| s.started_at)
                    .map(|t| format_compact_duration(t.elapsed().as_secs()));
                let session_started_clock = session.and_then(|s| s.started_clock.clone());

                let masked_target = if masked {
                    match &acc.target {
                        ServerTarget::LandSandBoat {
                            auth_port,
                            data_port,
                            view_port,
                            tls,
                            hairpin,
                            ..
                        } => ServerTarget::LandSandBoat {
                            name: "Private Server".into(),
                            host: "••••••••".into(),
                            auth_port: *auth_port,
                            data_port: *data_port,
                            view_port: *view_port,
                            tls: *tls,
                            hairpin: *hairpin,
                            fingerprint_sha256: None,
                        },
                        other => other.clone(),
                    }
                } else {
                    acc.target.clone()
                };

                AccountView {
                    index,
                    id: acc.id.clone(),
                    display_name: if masked {
                        format!("Account {}", index + 1)
                    } else {
                        acc.name.clone()
                    },
                    raw_name: if masked {
                        format!("Account {}", index + 1)
                    } else {
                        acc.name.clone()
                    },
                    pol_id: if masked && !acc.pol_id.is_empty() {
                        "••••••••".into()
                    } else {
                        acc.pol_id.clone()
                    },
                    checked: acc.checked,
                    selected: index == self.selected_account,
                    is_private: acc.target.is_private(),
                    server_label: if acc.target.is_private() {
                        if masked {
                            "Private Server".into()
                        } else {
                            acc.target.short_name().to_string()
                        }
                    } else {
                        acc.hook.label().to_string()
                    },
                    target: masked_target,
                    install_id: acc.install_id.clone(),
                    hook: acc.hook,
                    windower_profile: acc.windower_profile.clone(),
                    ashita_ini: acc.ashita_ini.clone(),
                    portrait: if masked { None } else { acc.portrait.clone() },
                    eco: acc.eco,
                    mute_in_background: acc.mute_in_background,
                    auto_login_slot: acc.auto_login_slot,
                    pre_sign_in: acc.pre_sign_in,
                    effective_pre_sign_in: acc.effective_pre_sign_in(self.config.settings.pre_sign_in),
                    prevent_idle_priority: acc.prevent_idle_priority,
                    block_unfocused_pad: acc.block_unfocused_pad,
                    resolution: (width, height),
                    window_mode,
                    window_pos: acc.virtual_config.window_pos,
                    window_size: acc.virtual_config.window_size,
                    sound_enabled,
                    virtual_dwords: acc.virtual_config.dwords.clone(),
                    pad_flags,
                    padsin,
                    playtime_secs: acc.playtime_secs,
                    sessions_count: acc.sessions_count,
                    last_played: acc.last_played.clone(),
                    session_elapsed_label,
                    session_started_clock,
                    has_saved_credentials: self.vault.has_credentials(&acc.id),
                    has_totp,
                    lamp,
                    status_text,
                    pre_signing_in: session.is_some_and(|s| s.pre_signing_in),
                    needs_otp,
                    telemetry,
                }
            })
            .collect();

        let picked_count = accounts.iter().filter(|a| a.checked).count();
        let is_live_game = |a: &AccountView| {
            a.lamp == AccountLamp::Game || (a.lamp == AccountLamp::Working && !a.pre_signing_in)
        };
        let picked_running_count = accounts
            .iter()
            .filter(|a| a.checked && is_live_game(a))
            .count();
        let running_count = accounts.iter().filter(|a| is_live_game(a)).count();
        let signing_in_count = accounts.iter().filter(|a| a.pre_signing_in).count();
        let signed_in_count = accounts
            .iter()
            .filter(|a| a.lamp == AccountLamp::SignedIn)
            .count();
        let all_picked_running = picked_count > 0
            && accounts.iter().filter(|a| a.checked).all(is_live_game);
        let zero_gpu_count = accounts
            .iter()
            .filter(|a| {
                is_live_game(a)
                    && matches!(a.eco, EcoMode::ZeroGpu { .. } | EcoMode::Ghost { .. })
            })
            .count();

        let picked_names = accounts
            .iter()
            .filter(|a| a.checked)
            .map(|a| a.display_name.as_str())
            .collect::<Vec<_>>()
            .join(", ");

        let picked_hook_label = {
            let mut it = accounts.iter().filter(|a| a.checked);
            match it.next() {
                None => "Windower 4",
                Some(first) => {
                    let h = first.hook;
                    if it.all(|a| a.hook == h) {
                        h.label()
                    } else {
                        "Mixed"
                    }
                }
            }
        };

        let social = self.build_social_snapshot(masked, &sensitive);

        let filtered_news: Vec<NewsItem> = self
            .news
            .iter()
            .filter(|item| match self.news_filter {
                NewsFilter::All => true,
                NewsFilter::Updates => item.kind == NewsKind::Update,
                NewsFilter::Events => item.kind == NewsKind::Event,
                NewsFilter::Maintenance => item.kind == NewsKind::Maintenance,
            })
            .cloned()
            .collect();

        let mut settings_view = self.config.settings.clone();
        if masked {
            settings_view.windower_path = settings_view.windower_path.as_deref().map(&scrub);
            settings_view.ashita_path = settings_view.ashita_path.as_deref().map(&scrub);
            settings_view.installer_dir = settings_view.installer_dir.as_deref().map(&scrub);
            settings_view.install_prefix_dir =
                settings_view.install_prefix_dir.as_deref().map(&scrub);
            settings_view.reshade_preset_name =
                settings_view.reshade_preset_name.as_deref().map(&scrub);
            for comp in &mut settings_view.companion_programs {
                comp.path = PathBuf::from(scrub(&comp.path.to_string_lossy()));
            }
        }
        let groups_view: Vec<AccountGroup> = if masked {
            self.config
                .groups
                .iter()
                .enumerate()
                .map(|(i, g)| AccountGroup {
                    id: g.id.clone(),
                    name: format!("Group {}", i + 1),
                    account_ids: g.account_ids.clone(),
                })
                .collect()
        } else {
            self.config.groups.clone()
        };
        let installs_view: Vec<Installation> = if masked {
            self.config
                .installations
                .iter()
                .map(|inst| Installation {
                    id: inst.id.clone(),
                    name: scrub(&inst.name),
                    region: inst.region,
                    ffxi_dir: scrub(&inst.ffxi_dir),
                    pol_dir: scrub(&inst.pol_dir),
                    patch_locked: inst.patch_locked,
                    wrapper: inst.wrapper,
                    wine_prefix: inst.wine_prefix.as_deref().map(&scrub),
                    proton_path: inst.proton_path.as_deref().map(&scrub),
                })
                .collect()
        } else {
            self.config.installations.clone()
        };
        let mut installer_status_view = self.installer_status.clone();
        if masked {
            installer_status_view.installer_dir = PathBuf::from(scrub(
                &installer_status_view.installer_dir.to_string_lossy(),
            ));
            installer_status_view.linux_prefix = installer_status_view
                .linux_prefix
                .as_ref()
                .map(|p| PathBuf::from(scrub(&p.to_string_lossy())));
        }

        AppSnapshot {
            settings: settings_view,
            greeting: local_greeting(),
            clock: VanaClock::now(),
            accounts,
            groups: groups_view,
            installations: installs_view,
            selected_account: self.selected_account,
            picked_count,
            picked_running_count,
            running_count,
            signing_in_count,
            signed_in_count,
            all_picked_running,
            zero_gpu_count,
            picked_names,
            picked_hook_label,
            social,
            news: if filtered_news.is_empty() {
                self.news.clone()
            } else {
                filtered_news
            },
            total_news_count: self.news.len(),
            news_filter: self.news_filter,
            news_is_live: self.news_is_live,
            news_loading: self.news_loading,
            windower_detected: self.discovered.windower_hook_dll.is_some()
                || self.config.settings.windower_path.is_some(),
            windower_exe_available: self.cached_windower_exe_available,
            windower_linux_deps_ready: self.cached_windower_linux_deps_ready,
            windower_resolved_path: self
                .config
                .settings
                .windower_path
                .clone()
                .or_else(|| {
                    self.discovered
                        .windower_hook_dll
                        .as_ref()
                        .map(|p| p.to_string_lossy().into_owned())
                })
                .map(|p| scrub(&p)),
            ashita_detected: self.discovered.ashita_dll.is_some()
                || self.config.settings.ashita_path.is_some(),
            ashita_resolved_path: self
                .config
                .settings
                .ashita_path
                .clone()
                .or_else(|| {
                    self.discovered
                        .ashita_dll
                        .as_ref()
                        .map(|p| p.to_string_lossy().into_owned())
                })
                .map(|p| scrub(&p)),
            windower_profiles: self.windower_profiles.clone(),
            ashita_inis: self.ashita_inis.clone(),
            monitors: self.monitors.clone(),
            linux_compositor: self.linux_compositor,
            system_health: self.system_health.clone(),
            game_compat: self.game_compat.clone().map(|mut gc| {
                if masked {
                    gc.install_name = scrub(&gc.install_name);
                }
                gc
            }),
            pol_portrait_dir: self
                .pol_portrait_dir
                .as_ref()
                .map(|p| PathBuf::from(scrub(&p.to_string_lossy()))),
            pol_portrait_sheets: self.pol_portrait_sheets.clone(),
            hotkey_statuses: self.hotkeys.status_snapshot(),
            install_versions: self.install_versions.clone(),
            install_update_status: self.install_update_status.clone(),
            picked_needs_update: self.picked_retail_needs_update(),
            update_job: self.update_job.clone(),
            last_update_result: self.last_update_result.clone(),
            installer_region: self.installer_region,
            installer_status: installer_status_view,
            install_job: self.install_job.clone().map(|mut j| {
                if masked {
                    j.detail = scrub(&j.detail);
                }
                j
            }),
            tool_install_job: self.tool_install_job.clone().map(|mut j| {
                if masked {
                    j.detail = scrub(&j.detail);
                }
                j
            }),
            crashed: {
                let now = Instant::now();
                self.crashed
                    .iter()
                    .map(|c| {
                        let relaunch_in_secs = self
                            .pending_crash_relaunches
                            .get(&c.account_id)
                            .map(|due| due.saturating_duration_since(now).as_secs().max(1));
                        let display_name = if masked {
                            self.config
                                .accounts
                                .iter()
                                .position(|a| a.id == c.account_id)
                                .map(|idx| format!("Account {}", idx + 1))
                                .unwrap_or_else(|| "Account".into())
                        } else {
                            c.display_name.clone()
                        };
                        CrashedAccountView {
                            account_id: c.account_id.clone(),
                            display_name,
                            reason: scrub(&c.reason),
                            relaunch_in_secs,
                        }
                    })
                    .collect()
            },
            backups: self.backups.clone(),
            game_settings_backups: self.game_settings_backups.clone(),
            vault_error: self.vault.access_error.as_deref().map(&scrub),
            can_undo_layout: !self.layout_undo_saved.is_empty(),
            dgvoodoo_installed: self.cached_dgvoodoo_installed,
            dg_job: self.dg_job.clone().map(|mut j| {
                if masked {
                    j.step = scrub(&j.step);
                    j.error = j.error.as_deref().map(&scrub);
                }
                j
            }),
            xiris_installed: self.cached_xiris_installed,
            xiris_version: self.cached_xiris_version.clone(),
            xiris_job: self.xiris_job.clone().map(|mut j| {
                if masked {
                    j.step = scrub(&j.step);
                    j.error = j.error.as_deref().map(&scrub);
                }
                j
            }),
            xiris_update: self.xiris_update.clone(),
            xiris_addons: self.cached_xiris_addons,
            reshade_preset_staged: self.cached_reshade_preset_staged,
            discord_status: self.discord_status,
            market_searching: self.market_searching,
            market_search: self.market_search.clone(),
            release_update: self.release_update.clone(),
            prereq_job: self.prereq_job.clone(),
            playonline_import_detected: self.cached_playonline_import_detected,
            forest_detected: self.cached_forest_detected,
            logs: if masked {
                self.logs
                    .snapshot()
                    .into_iter()
                    .map(|mut entry| {
                        entry.target = scrub(&entry.target);
                        entry.message = scrub(&entry.message);
                        entry
                    })
                    .collect()
            } else {
                self.logs.snapshot()
            },
        }
    }

    /// Refresh all filesystem probe booleans cached on `Engine` so `snapshot()` performs zero disk I/O.
    fn refresh_fs_probe_cache(&mut self) {
        self.cached_windower_exe_available = self.find_windower_exe().is_some();
        let (pfx, _) = self.primary_wine_prefix_and_proton();
        self.cached_windower_linux_deps_ready = prefix_has_dotnet48(pfx.as_deref());
        self.cached_dgvoodoo_installed =
            graphics::dgvoodoo_installed(&graphics::dgvoodoo_dir(&self.data_dir));
        self.cached_xiris_installed =
            graphics::xiris_installed(&graphics::xiris_dir(&self.data_dir));
        self.cached_xiris_version = graphics::xiris_installed_version(&self.data_dir);
        let windower_dir = self.resolved_windower_dir();
        let ashita_dir = self.resolved_ashita_dir();
        self.cached_xiris_addons =
            graphics::xiris_addon_status(windower_dir.as_deref(), ashita_dir.as_deref());
        self.cached_reshade_preset_staged = graphics::reshade_preset_staged(&self.data_dir);
        self.cached_playonline_import_detected =
            !discover_playonline_member_files(&self.config.installations).is_empty();
        self.cached_forest_detected = forest_data_dir().is_some();
        self.cached_install_exists.clear();
        self.cached_install_has_patch_ver.clear();
        for inst in &self.config.installations {
            let exists = Self::install_exists_on_disk(inst);
            self.cached_install_exists.insert(inst.id.clone(), exists);
            let has_ver = exists && has_patch_ver_files(inst);
            self.cached_install_has_patch_ver
                .insert(inst.id.clone(), has_ver);
        }
        self.reconcile_reshade_state();
    }

    fn selected_install_id(&self) -> Option<&str> {
        self.config
            .accounts
            .get(self.selected_account)
            .or_else(|| self.config.accounts.first())
            .map(|a| a.install_id.as_str())
    }

    fn visible_live_wayland_slot(&self, target_idx: usize) -> usize {
        self.config
            .accounts
            .iter()
            .take(target_idx)
            .filter(|a| {
                self.sessions
                    .get(&a.id)
                    .is_some_and(|s| s.is_live_game() && !s.telemetry.window_hidden)
            })
            .count()
    }

    fn reconcile_reshade_state(&mut self) {
        if let Some(on_disk) = graphics::detect_reshade_dll_state(&self.data_dir)
            && self.config.settings.reshade_enabled != on_disk
        {
            self.config.settings.reshade_enabled = on_disk;
            if self.config_load_error.is_none() {
                let _ = self.config.save(&self.data_dir);
            }
        }
        if self.config.settings.reshade_preset_name.is_none() && self.cached_reshade_preset_staged {
            self.config.settings.reshade_preset_name = Some("CrystalPreset.ini".into());
        }
    }

    fn maybe_auto_install_dgvoodoo(&mut self) {
        #[cfg(not(test))]
        {
            let needs_dg = self
                .config
                .installations
                .iter()
                .any(|i| i.wrapper == GraphicsWrapper::DgVoodoo2);
            if needs_dg
                && !self.cached_dgvoodoo_installed
                && !self.dg_job.as_ref().is_some_and(|j| j.active)
            {
                self.logs.info(
                    "graphics",
                    "Auto-installing managed dgVoodoo2 so Play works immediately with tuned settings",
                );
                self.dispatch(EngineAction::InstallDgVoodoo);
            }
        }
    }

    fn resolve_social_peer_handle(&self, peer_or_alias: &str) -> String {
        let trimmed = peer_or_alias.trim();
        if let Some(num_s) = trimmed.strip_prefix("Friend ")
            && let Ok(n) = num_s.trim().parse::<usize>()
            && n >= 1
            && let Some(entry) = self.social_store.friends.get(n - 1)
        {
            return entry.handle.clone();
        }
        trimmed.to_string()
    }

    fn collect_sensitive_tokens(&self) -> Vec<String> {
        let mut tokens: Vec<String> = Vec::new();
        let mut push_tok = |s: &str| {
            let t = s.trim();
            if t.len() >= 2 && !tokens.iter().any(|existing| existing == t) {
                tokens.push(t.to_string());
            }
        };
        for acc in &self.config.accounts {
            push_tok(&acc.name);
            push_tok(&acc.pol_id);
            if let ServerTarget::LandSandBoat { ref host, .. } = acc.target
                && !host.eq_ignore_ascii_case("localhost")
                && host != "127.0.0.1"
            {
                push_tok(host);
            }
            if let Some(c) = self.vault.get(&acc.id) {
                push_tok(&c.se_id);
                push_tok(&c.se_password);
                push_tok(&c.pol_password);
                push_tok(&c.lsb_username);
                push_tok(&c.lsb_password);
                if let Some(ref totp) = c.totp_secret {
                    push_tok(totp);
                }
            }
            if let Some(tok) = self.supervisor.session_token_hex(&acc.id) {
                push_tok(&tok);
            }
            if let Some(sess) = self.sessions.get(&acc.id)
                && let Some(ref rtok) = sess.reattach_token
            {
                push_tok(rtok);
            }
        }
        for f in &self.social_store.friends {
            push_tok(&f.handle);
            if let Some(ref ch) = f.character {
                push_tok(ch);
            }
        }
        for b in &self.social_store.blocked {
            push_tok(&b.handle);
        }
        for m in &self.social_store.messages {
            push_tok(&m.peer_handle);
        }
        tokens
    }

    fn primary_wine_prefix_and_proton(&self) -> (Option<String>, Option<String>) {
        self.config
            .installations
            .iter()
            .find(|i| !i.patch_locked && i.wine_prefix.is_some())
            .or_else(|| {
                self.config
                    .installations
                    .iter()
                    .find(|i| i.wine_prefix.is_some())
            })
            .map(|i| (i.wine_prefix.clone(), i.proton_path.clone()))
            .unwrap_or((None, None))
    }

    fn resolved_windower_dir(&self) -> Option<PathBuf> {
        let configured = self
            .config
            .settings
            .windower_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .map(|p| {
                if p.is_dir() {
                    p
                } else {
                    p.parent().map(std::path::Path::to_path_buf).unwrap_or(p)
                }
            })
            .filter(|p| p.is_dir());
        configured.or_else(|| {
            self.discovered
                .windower_hook_dll
                .as_deref()
                .and_then(std::path::Path::parent)
                .filter(|p| p.is_dir())
                .map(std::path::Path::to_path_buf)
        })
    }

    fn resolved_ashita_dir(&self) -> Option<PathBuf> {
        let configured = self
            .config
            .settings
            .ashita_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .map(|p| {
                if p.is_dir() {
                    p
                } else {
                    p.parent().map(std::path::Path::to_path_buf).unwrap_or(p)
                }
            })
            .filter(|p| p.is_dir());
        configured.or_else(|| {
            self.discovered
                .ashita_dll
                .as_deref()
                .and_then(std::path::Path::parent)
                .filter(|p| p.is_dir())
                .map(std::path::Path::to_path_buf)
        })
    }

    fn find_windower_exe(&self) -> Option<PathBuf> {
        let mut dirs: Vec<PathBuf> = Vec::new();
        if let Some(ref raw) = self.config.settings.windower_path {
            let p = PathBuf::from(raw.trim());
            if p.is_dir() {
                dirs.push(p);
            } else if let Some(parent) = p.parent() {
                dirs.push(parent.to_path_buf());
            }
        }
        if let Some(ref hook) = self.discovered.windower_hook_dll
            && let Some(parent) = hook.parent()
        {
            dirs.push(parent.to_path_buf());
        }
        let prefix = self
            .config
            .installations
            .iter()
            .find(|i| !i.patch_locked && i.wine_prefix.is_some())
            .or_else(|| {
                self.config
                    .installations
                    .iter()
                    .find(|i| i.wine_prefix.is_some())
            })
            .and_then(|i| i.wine_prefix.as_deref());
        dirs.push(resolve_windower_install_dir(prefix, &self.data_dir));
        for dir in dirs {
            let exe = dir.join("Windower.exe");
            if exe.is_file() {
                return Some(exe);
            }
        }
        None
    }

    fn resolved_hook_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        for raw in [
            self.config.settings.windower_path.as_deref(),
            self.config.settings.ashita_path.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            let p = PathBuf::from(raw);
            let dir = if p.is_dir() {
                p
            } else if let Some(parent) = p.parent() {
                parent.to_path_buf()
            } else {
                continue;
            };
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        for p in [
            self.discovered.windower_hook_dll.as_deref(),
            self.discovered.ashita_dll.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(parent) = p.parent() {
                let d = parent.to_path_buf();
                if !dirs.contains(&d) {
                    dirs.push(d);
                }
            }
        }
        dirs
    }

    fn shutdown_index(&mut self, idx: usize) {
        let Some(acc) = self.config.accounts.get(idx).cloned() else {
            return;
        };
        let is_live = self.sessions.get(&acc.id).is_some_and(|s| {
            matches!(s.lamp, AccountLamp::Game | AccountLamp::Working | AccountLamp::Code)
        });
        if !is_live {
            return;
        }
        let already_shutting_down = self
            .sessions
            .get(&acc.id)
            .is_some_and(|s| s.shutdown_requested);
        let force_now = self.config.settings.close_games_instantly || already_shutting_down;

        if !self.supervisor.has_host(&acc.id)
            && self
                .sessions
                .get(&acc.id)
                .is_some_and(|s| s.external_live && s.external_pid.is_some())
        {
            // The game runs inside the bootloader's process and its window isn't named after
            // the account: it is closed from the game, and the session ends with the process.
            if let Some(s) = self.sessions.get_mut(&acc.id) {
                s.shutdown_requested = false;
                s.status_text = "In game: close it from the game".into();
            }
            return;
        }
        if !self.supervisor.has_host(&acc.id)
            && self.sessions.get(&acc.id).is_some_and(|s| s.external_live)
        {
            let closed = close_live_ffxi_window_for_account(
                self.linux_compositor,
                &acc.name,
                force_now,
            );
            if force_now || !closed {
                if let Some(s) = self.sessions.get_mut(&acc.id) {
                    s.external_live = false;
                    s.shutdown_requested = false;
                    s.reattach_port = None;
                    s.lamp = AccountLamp::Ready;
                    s.status_text = "Ready".into();
                    s.started_at = None;
                    s.started_clock = None;
                }
                self.logs.info(
                    "engine",
                    if closed {
                        format!("Force-stopped detected FFXI window for '{}'", acc.name)
                    } else {
                        format!("Detected FFXI window for '{}' is already closed", acc.name)
                    },
                );
            } else {
                if let Some(s) = self.sessions.get_mut(&acc.id) {
                    s.shutdown_requested = true;
                    s.status_text = "Shutting down…".into();
                }
                self.logs.info(
                    "engine",
                    format!("Closing detected FFXI window for '{}' (click Force stop to kill immediately)", acc.name),
                );
            }
            self.sync_live_sessions_file();
            return;
        }

        let cmd = if force_now {
            HostCommand::ForceTerminate
        } else {
            HostCommand::Shutdown
        };
        let sent_ok = self.supervisor.send(&acc.id, cmd).is_ok();
        if !sent_ok {
            let _ = close_live_ffxi_window_for_account(self.linux_compositor, &acc.name, force_now);
        }
        if let Some(s) = self.sessions.get_mut(&acc.id) {
            s.shutdown_requested = true;
            s.reattach_port = None;
            s.reattach_token = None;
            if force_now || !sent_ok || s.lamp != AccountLamp::Game {
                s.lamp = AccountLamp::Ready;
                s.status_text = "Ready".into();
            } else {
                s.status_text = "Shutting down…".into();
            }
        }
        self.sync_live_sessions_file();
    }

    fn live_sessions_path(&self) -> PathBuf {
        self.data_dir.join("live_sessions.json")
    }

    fn sync_live_sessions_file(&self) {
        let records: Vec<LiveSessionRecord> = self
            .sessions
            .iter()
            .filter_map(|(acc_id, s)| {
                if !s.is_live_game() || s.shutdown_requested {
                    return None;
                }
                let port = s.reattach_port?;
                let (reattach_token, fallback_token) = if let Some(ref rtok) = s.reattach_token {
                    (Some(rtok.clone()), String::new())
                } else {
                    (None, self.supervisor.session_token_hex(acc_id)?)
                };
                Some(LiveSessionRecord {
                    account_id: acc_id.clone(),
                    reattach_port: port,
                    token_hex: fallback_token,
                    reattach_token,
                    pid: s.host_pid,
                    start_time: s.host_start_time,
                    bootstrapped_with_ashita: s.bootstrapped_with_ashita,
                    host_wrapper: s.host_wrapper,
                    started_clock: s.started_clock.clone(),
                })
            })
            .collect();
        let path = self.live_sessions_path();
        if records.is_empty() {
            let _ = std::fs::remove_file(&path);
            return;
        }
        if let Ok(json) = serde_json::to_vec_pretty(&records) {
            let _ = crate::util::write_private_atomic(&path, &json);
        }
    }

    /// Reattach to any live `pol.exe` hosts left running from a previous Crystal Launcher session,
    /// and detect unmanaged live FFXI windows so background pre-sign-in never kicks an active player.
    fn reattach_live_sessions(&mut self) {
        let path = self.live_sessions_path();
        if let Ok(bytes) = std::fs::read(&path)
            && let Ok(records) = serde_json::from_slice::<Vec<LiveSessionRecord>>(&bytes)
        {
            for rec in records {
                let Some(acc) = self
                    .config
                    .accounts
                    .iter()
                    .find(|a| a.id == rec.account_id)
                    .cloned()
                else {
                    continue;
                };
                let auth_token = rec
                    .reattach_token
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&rec.token_hex);
                if auth_token.is_empty() {
                    continue;
                }
                let inst = self
                    .config
                    .installations
                    .iter()
                    .find(|i| i.id == acc.install_id);
                if self
                    .supervisor
                    .reattach(
                        rec.account_id.clone(),
                        &acc.name,
                        rec.reattach_port,
                        auth_token,
                        rec.pid,
                        rec.start_time,
                        inst,
                    )
                    .is_ok()
                {
                    let sess = self.sessions.entry(rec.account_id).or_default();
                    sess.lamp = AccountLamp::Game;
                    sess.status_text = "In game".into();
                    sess.bootstrapped_with_ashita = rec.bootstrapped_with_ashita;
                    sess.host_wrapper = rec.host_wrapper;
                    sess.reattach_port = Some(rec.reattach_port);
                    sess.reattach_token = Some(auth_token.to_string());
                    sess.host_pid = rec.pid;
                    sess.host_start_time = rec.start_time;
                    sess.reattached = true;
                    sess.external_live = false;
                    sess.last_pushed_focus = None;
                    sess.started_at = Some(Instant::now());
                    sess.started_clock = rec
                        .started_clock
                        .or_else(|| Some(chrono::Local::now().format("%H:%M").to_string()));
                    let _ = self.supervisor.send(&acc.id, HostCommand::SetEcoMode(acc.eco));
                    self.suspend_social_for_account(&acc.id);
                }
            }
            self.sync_live_sessions_file();
        }

        // Layer 2 safety net: detect any already-open FFXI window matching a configured account
        // name (e.g. launched externally or by a pre-reattach host) so auto pre-sign-in won't
        // log in a second time and disconnect the live character.
        let comp = self.linux_compositor;
        for acc in self.config.accounts.clone() {
            if self.supervisor.has_host(&acc.id) {
                continue;
            }
            if has_live_ffxi_window_for_account(comp, &acc.name) {
                let sess = self.sessions.entry(acc.id.clone()).or_default();
                sess.lamp = AccountLamp::Game;
                sess.status_text = "In game (detected)".into();
                sess.external_live = true;
                sess.started_at = Some(Instant::now());
                sess.started_clock = Some(chrono::Local::now().format("%H:%M").to_string());
                self.logs.info(
                    "engine",
                    format!(
                        "Detected live FFXI window for '{}' — skipping pre-sign-in to protect active session",
                        acc.name
                    ),
                );
            }
        }
    }

    fn refresh_hook_profiles(&mut self) {
        self.windower_profiles = discover_windower_profiles(
            self.config.settings.windower_path.as_deref(),
            self.discovered.windower_hook_dll.as_deref(),
        );
        self.ashita_inis = discover_ashita_inis(
            self.config.settings.ashita_path.as_deref(),
            self.discovered.ashita_dll.as_deref(),
        );
    }

    fn unique_account_id(&self, prefix: &str) -> String {
        for n in 1usize.. {
            let candidate = format!("{prefix}-{n}");
            if !self.config.accounts.iter().any(|a| a.id == candidate) {
                return candidate;
            }
        }
        unreachable!()
    }

    /// Push authoritative Linux Wayland compositor window focus (`is_focused`) into live
    /// Wine/Proton game hosts so Eco, Zero-GPU, and Ghost respond accurately when native Linux
    /// windows (Crystal Launcher, browsers, Discord, IDEs) take focus.
    fn sync_compositor_focus(&mut self, force: bool) {
        let Some(ctrl_mode) = self
            .linux_compositor
            .map(LinuxCompositor::window_control_mode)
        else {
            return;
        };
        if matches!(ctrl_mode, WindowControlMode::DirectWin32) {
            return;
        }
        if !force && self.last_compositor_focus_poll.elapsed() < Duration::from_millis(180) {
            return;
        }
        let live: Vec<(String, String, Option<String>, bool)> = self
            .config
            .accounts
            .iter()
            .filter_map(|acc| {
                if !self.supervisor.has_host(&acc.id) {
                    return None;
                }
                let sess = self.sessions.get(&acc.id)?;
                let has_d3d_window = sess.lamp == AccountLamp::Game
                    || sess.logged_d3d_milestone
                    || sess.telemetry.frame_count > 0;
                if !has_d3d_window {
                    return None;
                }
                Some((
                    acc.id.clone(),
                    acc.name.clone(),
                    sess.telemetry.window_title.clone(),
                    sess.telemetry.window_hidden,
                ))
            })
            .collect();
        if live.is_empty() {
            return;
        }
        self.last_compositor_focus_poll = Instant::now();

        match ctrl_mode {
            WindowControlMode::CompositorIpc(comp) => {
                let all_names: Vec<&str> =
                    self.config.accounts.iter().map(|a| a.name.as_str()).collect();
                let Some(windows) =
                    query_linux_compositor_ffxi_windows(comp, &self.monitors, &all_names)
                else {
                    return;
                };
                let live_meta: Vec<(&str, Option<&str>, bool)> = live
                    .iter()
                    .map(|(_, name, title, hidden)| (name.as_str(), title.as_deref(), *hidden))
                    .collect();
                let focus_states = resolve_account_focus_states_with_titles(&windows, &live_meta);

                for ((acc_id, _, _, _), focused) in live.into_iter().zip(focus_states) {
                    let target = Some(focused);
                    let should_send = force
                        || self
                            .sessions
                            .get(&acc_id)
                            .is_some_and(|s| s.last_pushed_focus != Some(target));
                    if should_send {
                        let _ = self
                            .supervisor
                            .send(&acc_id, HostCommand::SetExternalFocus { focused: target });
                        if let Some(sess) = self.sessions.get_mut(&acc_id) {
                            sess.last_pushed_focus = Some(target);
                        }
                    }
                }
            }
            WindowControlMode::WaylandSizeOnly => {
                // On KDE/GNOME/COSMIC Wayland, XWayland clears root `_NET_ACTIVE_WINDOW` (`0`)
                // whenever a native Wayland window holds focus, while setting it nonzero when
                // any XWayland window holds focus (where Win32 `GetForegroundWindow()` inside Wine
                // accurately distinguishes among multiple FFXI windows).
                let Some(active_xid) = query_x11_root_active_window() else {
                    return;
                };
                let target: Option<bool> = if active_xid == 0 {
                    Some(false)
                } else {
                    None
                };
                for (acc_id, _, _, _) in live {
                    let should_send = force
                        || self
                            .sessions
                            .get(&acc_id)
                            .is_some_and(|s| s.last_pushed_focus != Some(target));
                    if should_send {
                        let _ = self
                            .supervisor
                            .send(&acc_id, HostCommand::SetExternalFocus { focused: target });
                        if let Some(sess) = self.sessions.get_mut(&acc_id) {
                            sess.last_pushed_focus = Some(target);
                        }
                    }
                }
            }
            WindowControlMode::DirectWin32 => {}
        }
    }

    fn running_account_indices(&self) -> Vec<usize> {
        self.config
            .accounts
            .iter()
            .enumerate()
            .filter(|(_, a)| self.sessions.get(&a.id).is_some_and(LiveSession::is_live_game))
            .map(|(i, _)| i)
            .collect()
    }

    fn apply_preset_to_accounts(&mut self) {
        let count = self.config.accounts.len();
        if count == 0 {
            return;
        }
        let monitors = if self.monitors.is_empty() {
            discover_monitors()
        } else {
            self.monitors.clone()
        };
        let rects = compute_multi_monitor_layout_rects(
            self.config.settings.layout_preset.as_str(),
            count,
            &monitors,
            self.config.settings.layout_monitor,
        );
        for (acc, (x, y, w, h)) in self.config.accounts.iter_mut().zip(rects) {
            acc.virtual_config.window_pos = Some((x, y));
            acc.virtual_config.window_size =
                Some((w.clamp(640, 7680) as u32, h.clamp(480, 4320) as u32));
        }
    }

    /// Move/resize a live game window across Windows, Linux X11, and Wayland compositors:
    /// - `CompositorIpc(Niri/Hyprland/Sway)`: sync physical size via Win32 `SWP_NOMOVE` first so
    ///   Wine updates `WM_NORMAL_HINTS` (preventing compositor max-size clamps on Reset/expand),
    ///   then apply native compositor placement on a lightweight background thread.
    /// - `WaylandSizeOnly` (KDE/GNOME/COSMIC/generic Wayland): sync physical size via `SWP_NOMOVE`
    ///   without sending XWayland `(x, y)` moves that can unmap borderless Wine windows.
    /// - `DirectWin32` (Windows + Linux X11): send Win32 `MoveWindow` directly.
    #[allow(clippy::too_many_arguments)]
    fn apply_window_rect_live(
        &self,
        idx: usize,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        apply_size: bool,
        fullscreen_preset: bool,
        retry_for_map: bool,
    ) {
        let Some(acc) = self.config.accounts.get(idx) else {
            return;
        };
        if !self.supervisor.has_host(&acc.id) {
            return;
        }
        let mode = self
            .linux_compositor
            .map(LinuxCompositor::window_control_mode)
            .unwrap_or(WindowControlMode::DirectWin32);
        match mode {
            WindowControlMode::CompositorIpc(comp) => {
                let monitors = if self.monitors.is_empty() {
                    discover_monitors()
                } else {
                    self.monitors.clone()
                };
                let target_mon =
                    crate::discovery::monitor_for_point(&monitors, x + (w as i32) / 2, y + (h as i32) / 2);
                let fills_monitor = fullscreen_preset
                    || target_mon.is_some_and(|m| {
                        (w as i32) >= m.width.saturating_sub(40)
                            && (h as i32) >= m.height.saturating_sub(40)
                    });
                let sync_hwnd_size = apply_size || fills_monitor;
                if sync_hwnd_size {
                    let (phys_w, phys_h) = target_mon
                        .map(|m| m.scale_to_physical(w as i32, h as i32))
                        .unwrap_or((w, h));
                    let _ = self.supervisor.send(
                        &acc.id,
                        HostCommand::ResizeWindow {
                            width: phys_w,
                            height: phys_h,
                        },
                    );
                }
                let acc_name = acc.name.clone();
                let live_title = self
                    .sessions
                    .get(&acc.id)
                    .and_then(|s| s.telemetry.window_title.clone());
                let acc_names: Vec<String> =
                    self.config.accounts.iter().map(|a| a.name.clone()).collect();
                let slot = self.visible_live_wayland_slot(idx);
                let logs = self.logs.clone();
                std::thread::Builder::new()
                    .name("crystal-wayland-layout".into())
                    .spawn(move || {
                        if sync_hwnd_size {
                            // Give Wine's winex11.drv + xwayland-satellite a beat to commit updated
                            // WM_NORMAL_HINTS before the compositor tiles/expands the window.
                            std::thread::sleep(Duration::from_millis(75));
                        }
                        let refs: Vec<&str> = acc_names.iter().map(String::as_str).collect();
                        let attempts = if retry_for_map { 4 } else { 1 };
                        for attempt in 0..attempts {
                            match apply_linux_compositor_window_rect(WaylandPlacement {
                                compositor: comp,
                                monitors: &monitors,
                                account_name: &acc_name,
                                live_title: live_title.as_deref(),
                                account_names: &refs,
                                slot_index: slot,
                                rect: (x, y, w, h),
                                apply_size,
                                fullscreen_preset,
                            }) {
                                Ok(msg) => {
                                    logs.info("layout", msg);
                                    return;
                                }
                                Err(err) => {
                                    if attempt + 1 < attempts {
                                        std::thread::sleep(Duration::from_millis(350));
                                    } else {
                                        logs.warn("layout", format!("Native placement skipped: {err}"));
                                    }
                                }
                            }
                        }
                    })
                    .ok();
            }
            WindowControlMode::WaylandSizeOnly => {
                let monitors = if self.monitors.is_empty() {
                    discover_monitors()
                } else {
                    self.monitors.clone()
                };
                let target_mon =
                    crate::discovery::monitor_for_point(&monitors, x + (w as i32) / 2, y + (h as i32) / 2);
                let fills_monitor = fullscreen_preset
                    || target_mon.is_some_and(|m| {
                        (w as i32) >= m.width.saturating_sub(40)
                            && (h as i32) >= m.height.saturating_sub(40)
                    });
                if apply_size || fills_monitor {
                    let (phys_w, phys_h) = target_mon
                        .map(|m| m.scale_to_physical(w as i32, h as i32))
                        .unwrap_or((w, h));
                    let _ = self.supervisor.send(
                        &acc.id,
                        HostCommand::ResizeWindow {
                            width: phys_w,
                            height: phys_h,
                        },
                    );
                }
            }
            WindowControlMode::DirectWin32 => {
                let _ = self.supervisor.send(
                    &acc.id,
                    HostCommand::MoveWindow {
                        x,
                        y,
                        width: apply_size.then_some(w),
                        height: apply_size.then_some(h),
                    },
                );
            }
        }
    }

    fn apply_saved_or_preset_rect_live(
        &self,
        idx: usize,
        retry_for_map: bool,
        force_restore_size: bool,
    ) {
        let Some(acc) = self.config.accounts.get(idx) else {
            return;
        };
        let win_mode = acc.virtual_config.dwords.get("0034").copied().unwrap_or(3);
        if win_mode == 0 {
            return;
        }
        let monitors = if self.monitors.is_empty() {
            discover_monitors()
        } else {
            self.monitors.clone()
        };
        let preset = self.config.settings.layout_preset.as_str();
        let rects = compute_multi_monitor_layout_rects(
            preset,
            self.config.accounts.len().max(1),
            &monitors,
            self.config.settings.layout_monitor,
        );
        let fallback = rects.get(idx).copied().unwrap_or((0, 0, 1920, 1080));
        let is_wayland = self
            .linux_compositor
            .is_some_and(LinuxCompositor::is_wayland);
        let (x, y, w, h) = if let Some((rx, ry)) = acc.virtual_config.window_pos {
            let (sw, sh) = acc
                .virtual_config
                .window_size
                .unwrap_or((fallback.2.max(640) as u32, fallback.3.max(480) as u32));
            (rx, ry, sw, sh)
        } else if force_restore_size && !is_wayland {
            let rw = acc
                .virtual_config
                .dwords
                .get("0001")
                .copied()
                .unwrap_or(fallback.2.max(640) as u32);
            let rh = acc
                .virtual_config
                .dwords
                .get("0002")
                .copied()
                .unwrap_or(fallback.3.max(480) as u32);
            (fallback.0, fallback.1, rw, rh)
        } else {
            (
                fallback.0,
                fallback.1,
                fallback.2.max(640) as u32,
                fallback.3.max(480) as u32,
            )
        };
        let apply_size =
            force_restore_size || self.config.settings.restore_window_size || preset == "main_large";
        let fullscreen_preset =
            preset == "fullscreen" && (force_restore_size || !self.config.settings.restore_window_size);
        self.apply_window_rect_live(idx, x, y, w, h, apply_size, fullscreen_preset, retry_for_map);
    }

    fn capture_layout_undo(&mut self) {
        self.layout_undo_saved = self
            .config
            .accounts
            .iter()
            .map(|a| {
                (
                    a.id.clone(),
                    a.virtual_config.window_pos,
                    a.virtual_config.window_size,
                )
            })
            .collect();
        for idx in self.running_account_indices() {
            if let Some(acc) = self.config.accounts.get(idx) {
                let _ = self
                    .supervisor
                    .send(&acc.id, HostCommand::CaptureWindowPlacement);
            }
        }
    }

    fn auto_tile_running(&mut self) {
        let running = self.running_account_indices();
        if running.is_empty() {
            self.logs.info(
                "layout",
                "No running FFXI windows to arrange — layout is saved for launch",
            );
            return;
        }
        self.capture_layout_undo();
        let monitors = if self.monitors.is_empty() {
            discover_monitors()
        } else {
            self.monitors.clone()
        };
        let preset = self.config.settings.layout_preset.as_str();
        let rects = compute_multi_monitor_layout_rects(
            preset,
            self.config.accounts.len().max(running.len()),
            &monitors,
            self.config.settings.layout_monitor,
        );
        let apply_size = self.config.settings.restore_window_size || preset == "main_large";
        let fullscreen_preset = preset == "fullscreen" && !self.config.settings.restore_window_size;
        let mut arranged = 0usize;
        let mut skipped_fs = 0usize;
        for (slot_i, idx) in running.into_iter().enumerate() {
            if let Some(acc) = self.config.accounts.get(idx) {
                let win_mode = acc.virtual_config.dwords.get("0034").copied().unwrap_or(3);
                if win_mode == 0 {
                    skipped_fs += 1;
                    continue;
                }
                let fallback = rects
                    .get(idx)
                    .or_else(|| rects.get(slot_i))
                    .copied()
                    .unwrap_or((0, 0, 1920, 1080));
                let (fx, fy, fw, fh) = if self.config.settings.remember_windows
                    && let Some((rx, ry)) = acc.virtual_config.window_pos
                {
                    let (sw, sh) = acc
                        .virtual_config
                        .window_size
                        .unwrap_or((fallback.2.max(640) as u32, fallback.3.max(480) as u32));
                    (rx, ry, sw, sh)
                } else {
                    (
                        fallback.0,
                        fallback.1,
                        fallback.2.max(640) as u32,
                        fallback.3.max(480) as u32,
                    )
                };
                self.apply_window_rect_live(
                    idx,
                    fx,
                    fy,
                    fw,
                    fh,
                    apply_size,
                    fullscreen_preset,
                    false,
                );
                arranged += 1;
            }
        }
        let target_label = self
            .config
            .settings
            .layout_monitor
            .and_then(|i| monitors.get(i))
            .map(|m| m.label.as_str())
            .unwrap_or("All monitors");
        if skipped_fs > 0 {
            self.logs.info(
                "layout",
                format!(
                    "Arranged {arranged} running window(s) ({preset}) on {target_label} ({skipped_fs} fullscreen left alone)"
                ),
            );
        } else {
            self.logs.info(
                "layout",
                format!("Arranged {arranged} running window(s) ({preset}) on {target_label}"),
            );
        }
    }

    fn current_focused_running_index(&self, running: &[usize]) -> Option<usize> {
        // On Linux tiling Wayland compositors, query authoritative compositor focus first so
        // manual Alt+Tab / mouse focus changes are respected when cycling via controller.
        if let Some(comp) = self
            .linux_compositor
            .filter(|c| c.is_tiling_wayland())
        {
            let all_names: Vec<&str> = self.config.accounts.iter().map(|a| a.name.as_str()).collect();
            if let Some(windows) =
                query_linux_compositor_ffxi_windows(comp, &self.monitors, &all_names)
                && !windows.is_empty()
            {
                let live_meta: Vec<(&str, Option<&str>, bool)> = running
                    .iter()
                    .filter_map(|&idx| {
                        self.config.accounts.get(idx).map(|a| {
                            let sess = self.sessions.get(&a.id);
                            let hidden = sess.is_some_and(|s| s.telemetry.window_hidden);
                            let title = sess.and_then(|s| s.telemetry.window_title.as_deref());
                            (a.name.as_str(), title, hidden)
                        })
                    })
                    .collect();
                let focus_states = resolve_account_focus_states_with_titles(&windows, &live_meta);
                if let Some((&idx, _)) = running
                    .iter()
                    .zip(focus_states)
                    .find(|&(_, focused)| focused)
                {
                    return Some(idx);
                }
            }
        }
        // Fallback: check live host telemetry (authoritative on Windows via GetForegroundWindow).
        running.iter().copied().find(|&idx| {
            self.config
                .accounts
                .get(idx)
                .and_then(|a| self.sessions.get(&a.id))
                .is_some_and(|s| s.telemetry.focused)
        })
    }

    fn handle_hotkey(&mut self, fired: FiredHotkey) {
        if fired.pad_mask != 0 {
            let running = self.running_account_indices();
            for idx in running {
                if let Some(acc) = self.config.accounts.get(idx) {
                    let _ = self.supervisor.send(
                        &acc.id,
                        HostCommand::ConsumePadButtons {
                            mask: fired.pad_mask,
                        },
                    );
                }
            }
        }
        match fired.event {
            HotkeyEvent::CycleNext | HotkeyEvent::CyclePrev => {
                let running = self.running_account_indices();
                if running.is_empty() {
                    return;
                }
                let step: isize = if matches!(fired.event, HotkeyEvent::CycleNext) {
                    1
                } else {
                    -1
                };
                let target_idx = if let Some(active_idx) = self.current_focused_running_index(&running) {
                    let cur_pos = running
                        .iter()
                        .position(|&i| i == active_idx)
                        .unwrap_or(0) as isize;
                    let next_pos = (cur_pos + step).rem_euclid(running.len() as isize) as usize;
                    running[next_pos]
                } else if running.contains(&self.last_focused_running) {
                    // No FFXI box is currently in front — bring the last active box straight to front.
                    self.last_focused_running
                } else if step > 0 {
                    running[0]
                } else {
                    *running.last().unwrap()
                };
                self.last_focused_running = target_idx;
                self.dispatch(EngineAction::FocusAccount(target_idx));
            }
            HotkeyEvent::FocusAccount(account_id) => {
                if let Some(idx) = self.config.accounts.iter().position(|a| a.id == account_id) {
                    self.last_focused_running = idx;
                    self.dispatch(EngineAction::FocusAccount(idx));
                }
            }
            HotkeyEvent::ToggleBackgroundEco => {
                let running = self.running_account_indices();
                if running.is_empty() {
                    return;
                }
                let any_throttled = running.iter().any(|&idx| {
                    self.config
                        .accounts
                        .get(idx)
                        .is_some_and(|a| !matches!(a.eco, EcoMode::Full))
                });
                let next_mode = if any_throttled {
                    EcoMode::Full
                } else {
                    EcoMode::default_zero_gpu()
                };
                for idx in running {
                    self.dispatch(EngineAction::SetAccountEco {
                        idx,
                        mode: next_mode,
                    });
                }
            }
            HotkeyEvent::AutoTile => {
                self.auto_tile_running();
            }
        }
    }

    /// Sign out any idle warm-standby or pre-signed-in hosts without touching live games.
    fn sign_out_idle_session(&mut self, id: &str) {
        if let Some(s) = self.sessions.get_mut(id) {
            s.shutdown_requested = true;
            s.parked = false;
            s.signed_in = false;
            s.lamp = AccountLamp::Ready;
            s.status_text = "Ready".into();
        }
        if self.supervisor.has_host(id) {
            let _ = self.supervisor.send(id, HostCommand::SignOut);
        }
    }

    pub fn shutdown_idle_hosts(&mut self) {
        let mut had_signed_in = false;
        let idle_ids: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, s)| {
                (s.parked || s.signed_in || s.lamp == AccountLamp::SignedIn)
                    && !matches!(s.lamp, AccountLamp::Game | AccountLamp::Working)
            })
            .map(|(id, _)| id.clone())
            .collect();

        for id in idle_ids {
            if self
                .sessions
                .get(&id)
                .is_some_and(|s| s.signed_in || s.lamp == AccountLamp::SignedIn)
            {
                had_signed_in = true;
            }
            self.sign_out_idle_session(&id);
        }
        if had_signed_in {
            std::thread::sleep(Duration::from_millis(120));
        }
    }

    fn spawn_startup_prefetch_all(&self) {
        for inst in &self.config.installations {
            if Self::install_exists_on_disk(inst) {
                spawn_startup_prefetch(
                    PathBuf::from(&inst.ffxi_dir),
                    PathBuf::from(&inst.pol_dir),
                    self.logs.clone(),
                );
            }
        }
    }

    fn sign_out_parked_hosts(&mut self) {
        let parked_ids: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, s)| {
                s.parked && !s.signed_in && !matches!(s.lamp, AccountLamp::Game | AccountLamp::Working)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in parked_ids {
            self.sign_out_idle_session(&id);
        }
    }

    fn sign_out_idle_hosts_for_install(&mut self, inst_id: &str) {
        self.stop_and_wait_idle_hosts_for_install(inst_id);
    }

    fn stop_and_wait_idle_hosts_for_install(&mut self, inst_id: &str) {
        let matching_indices: Vec<usize> = self
            .config
            .accounts
            .iter()
            .enumerate()
            .filter(|(_, a)| a.install_id == inst_id)
            .map(|(i, _)| i)
            .collect();
        self.pending_presigns
            .retain(|(idx, _)| !matching_indices.contains(idx));

        let ids: Vec<String> = matching_indices
            .into_iter()
            .filter_map(|idx| self.config.accounts.get(idx).map(|a| a.id.clone()))
            .collect();
        for id in ids {
            let is_live_game = self
                .sessions
                .get(&id)
                .is_some_and(LiveSession::is_live_game);
            if is_live_game {
                continue;
            }
            if self.supervisor.has_host(&id) {
                let _ = self.supervisor.stop_and_wait(&id, Duration::from_secs(3));
            }
            if let Some(s) = self.sessions.get_mut(&id)
                && (s.parked
                    || s.signed_in
                    || s.pre_signing_in
                    || matches!(s.lamp, AccountLamp::SignedIn | AccountLamp::Code))
            {
                s.shutdown_requested = false;
                s.parked = false;
                s.signed_in = false;
                s.pre_signing_in = false;
                s.pending_start_after_signin = false;
                s.needs_otp = false;
                s.lamp = AccountLamp::Ready;
                s.status_text = "Ready".into();
            }
        }
    }

    fn stop_and_wait_idle_hosts_for_wrapper(
        &mut self,
        wrapper: GraphicsWrapper,
        label: &str,
    ) -> bool {
        let active_game = self
            .sessions
            .values()
            .any(|s| s.is_live_game() && s.host_wrapper == wrapper);
        if active_game {
            self.logs.warn(
                "graphics",
                format!("Close running FFXI windows using {label} before removing it"),
            );
            return false;
        }
        let idle_ids: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, s)| !s.is_live_game() && s.host_wrapper == wrapper)
            .map(|(id, _)| id.clone())
            .collect();
        for id in idle_ids {
            if self.supervisor.has_host(&id) {
                let _ = self.supervisor.stop_and_wait(&id, Duration::from_secs(3));
            }
            if let Some(s) = self.sessions.get_mut(&id) {
                s.shutdown_requested = false;
                s.parked = false;
                s.signed_in = false;
                s.pre_signing_in = false;
                s.pending_start_after_signin = false;
                s.needs_otp = false;
                s.lamp = AccountLamp::Ready;
                s.status_text = "Ready".into();
            }
        }
        true
    }

    fn resolve_wrapper_host(&self, inst: &Installation) -> Result<Option<PathBuf>, String> {
        match inst.wrapper {
            GraphicsWrapper::DgVoodoo2 => graphics::sync_wrapper_host(
                &graphics::dgvoodoo_dir(&self.data_dir),
                self.supervisor.host_exe(),
            )
            .map(Some)
            .map_err(|err| err.to_string()),
            GraphicsWrapper::XIris => graphics::sync_xiris_host(
                &graphics::xiris_dir(&self.data_dir),
                self.supervisor.host_exe(),
            )
            .map(Some)
            .map_err(|err| err.to_string()),
            GraphicsWrapper::Native | GraphicsWrapper::DxvkD3d8 => Ok(None),
        }
    }

    fn maybe_park_warm_standby_for_install(&mut self, inst_id: &str) {
        if !self.config.settings.warm_standby
            || self.config.settings.pre_sign_in
            || !self.supervisor.host_exe_exists()
        {
            return;
        }
        let Some(inst) = self
            .config
            .installations
            .iter()
            .find(|i| i.id == inst_id)
            .cloned()
        else {
            return;
        };
        if !Self::install_exists_on_disk(&inst) {
            return;
        }
        // One warm standby host per installation keeps the OS / Wine prefix + `polcore.dll`
        // hot for every box in that installation with minimal RAM overhead.
        let already_warm_on_install = self.config.accounts.iter().any(|a| {
            a.install_id == inst_id && self.supervisor.has_host(&a.id)
        });
        if already_warm_on_install {
            return;
        }
        let candidate = self
            .config
            .accounts
            .iter()
            .find(|a| {
                a.install_id == inst_id
                    && a.checked
                    && !a.target.is_private()
                    && a.hook != HookLayer::Ashita4
            })
            .or_else(|| {
                self.config.accounts.iter().find(|a| {
                    a.install_id == inst_id
                        && !a.target.is_private()
                        && a.hook != HookLayer::Ashita4
                })
            })
            .cloned();
        let Some(acc) = candidate else {
            return;
        };
        let wrapper_host = match self.resolve_wrapper_host(&inst) {
            Ok(host) => host,
            Err(err) => {
                self.logs.info(
                    "graphics",
                    format!(
                        "Warm standby skipped for '{}': {err}",
                        inst.name
                    ),
                );
                return;
            }
        };
        let region = match acc.target {
            ServerTarget::Retail { region } => region,
            _ => inst.region,
        };
        let park_spec = ParkSpec {
            account_id: acc.id.clone(),
            display_name: acc.name.clone(),
            region,
            pol_dir: inst.pol_dir.clone(),
            ffxi_dir: inst.ffxi_dir.clone(),
        };
        let sess = self.sessions.entry(acc.id.clone()).or_default();
        sess.parked = true;
        sess.host_wrapper = inst.wrapper;
        sess.shutdown_requested = false;
        if let Err(err) = self
            .supervisor
            .park_with_host(park_spec, &inst, wrapper_host.as_deref())
        {
            sess.parked = false;
            self.logs.warn(
                "supervisor",
                format!("Warm standby skipped for '{}': {err}", acc.name),
            );
        }
    }

    fn has_any_auto_presign_for_install(&self, inst_id: &str) -> bool {
        let global = self.config.settings.pre_sign_in;
        self.config
            .accounts
            .iter()
            .any(|a| a.install_id == inst_id && a.effective_pre_sign_in(global))
    }

    fn queue_auto_presign_for_install(&mut self, inst_id: &str) {
        if !self.supervisor.host_exe_exists() {
            return;
        }
        let Some(inst) = self
            .config
            .installations
            .iter()
            .find(|i| i.id == inst_id)
            .cloned()
        else {
            return;
        };
        if !Self::install_exists_on_disk(&inst) {
            return;
        }
        let global_pre = self.config.settings.pre_sign_in;
        let mut stagger_slot = 0u64;
        let now = Instant::now();
        for (idx, acc) in self.config.accounts.iter().enumerate() {
            if acc.install_id != inst_id || !acc.effective_pre_sign_in(global_pre) {
                continue;
            }
            if !is_valid_pol_id(&acc.pol_id) || !self.vault.has_credentials(&acc.id) {
                continue;
            }
            let already_active = self.sessions.get(&acc.id).is_some_and(|s| {
                s.signed_in
                    || s.external_live
                    || matches!(
                        s.lamp,
                        AccountLamp::Game | AccountLamp::Working | AccountLamp::SignedIn | AccountLamp::Code
                    )
            });
            if already_active || self.pending_presigns.iter().any(|&(i, _)| i == idx) {
                continue;
            }
            let due = now + Duration::from_millis(stagger_slot * 1500);
            self.pending_presigns.push((idx, due));
            stagger_slot += 1;
        }
    }

    fn build_launch_spec(
        &mut self,
        idx: usize,
        start_game_immediately: bool,
        already_signed_in: bool,
    ) -> Option<(AccountProfile, Installation, LaunchSpec)> {
        let acc = self.config.accounts.get(idx)?.clone();
        let Some(inst) = self
            .config
            .installations
            .iter()
            .find(|i| i.id == acc.install_id)
            .cloned()
        else {
            self.logs.error(
                "engine",
                format!("Installation '{}' missing for '{}'", acc.install_id, acc.name),
            );
            return None;
        };

        let normalize_hook_dll = |raw: Option<String>, dll_name: &str| -> Option<String> {
            let s = raw?;
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            let p = std::path::Path::new(trimmed);
            if p.is_file()
                && p.file_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case(dll_name))
            {
                return Some(trimmed.to_string());
            }
            let dll_os = std::ffi::OsStr::new(dll_name);
            if p.is_dir() {
                let found = crate::util::join_case_insensitive(p, dll_os);
                if found.is_file() {
                    return Some(found.to_string_lossy().into_owned());
                }
            }
            if let Some(parent) = p.parent() {
                let found = crate::util::join_case_insensitive(parent, dll_os);
                if found.is_file() {
                    return Some(found.to_string_lossy().into_owned());
                }
            }
            None
        };

        let hook_dll_path = match acc.hook {
            HookLayer::Vanilla => None,
            HookLayer::Windower4 => normalize_hook_dll(
                self.config.settings.windower_path.clone(),
                "Hook.dll",
            )
            .or_else(|| {
                self.discovered
                    .windower_hook_dll
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
            }),
            HookLayer::Ashita4 => normalize_hook_dll(
                self.config.settings.ashita_path.clone(),
                "Ashita.dll",
            )
            .or_else(|| {
                self.discovered
                    .ashita_dll
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
            }),
        };

        let retail_auth = if matches!(acc.target, ServerTarget::Retail { .. }) && !already_signed_in {
            let mut creds = self.vault.get(&acc.id).cloned();
            let (pol_password, se_id, se_password, totp_secret) = match creds.as_mut() {
                Some(c) => (
                    std::mem::take(&mut c.pol_password),
                    std::mem::take(&mut c.se_id),
                    std::mem::take(&mut c.se_password),
                    c.totp_secret.take(),
                ),
                None => (String::new(), String::new(), String::new(), None),
            };
            let initial_otp = if let Some(secret) = totp_secret
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let key_id = if se_id.trim().is_empty() {
                    acc.id.as_str()
                } else {
                    se_id.as_str()
                };
                match claim_fresh_totp_inner(&mut self.used_totp_codes, key_id, secret) {
                    TotpClaim::Ready(code) => Some(code),
                    TotpClaim::WaitNextWindow { wait_secs } => {
                        let due = Instant::now() + Duration::from_secs(wait_secs);
                        if start_game_immediately {
                            self.deferred_totp_launches.retain(|&(i, _)| i != idx);
                            self.deferred_totp_launches.push((idx, due));
                        } else {
                            self.pending_presigns.retain(|&(i, _)| i != idx);
                            self.pending_presigns.push((idx, due));
                        }
                        let session = self.sessions.entry(acc.id.clone()).or_default();
                        session.lamp = AccountLamp::Working;
                        session.status_text = format!("Next OTP in {wait_secs}s");
                        self.logs.info(
                            "vault",
                            format!(
                                "Deferring '{}' by {wait_secs}s to wait for fresh TOTP window (prevents POL-5311)",
                                acc.name
                            ),
                        );
                        return None;
                    }
                    TotpClaim::Unavailable => None,
                }
            } else {
                None
            };
            Some(RetailAuthSpec {
                pol_id: acc.pol_id.clone(),
                pol_password,
                se_id,
                se_password,
                initial_otp,
                requires_otp: false,
            })
        } else {
            None
        };

        let mut spec = acc.to_launch_spec(
            &inst,
            hook_dll_path,
            retail_auth,
            self.config.settings.mute_bg_boxes,
        );
        spec.start_game_immediately = start_game_immediately;
        spec.keep_signed_in = self.config.settings.keep_signed_in
            && !acc.target.is_private()
            && acc.pre_sign_in != Some(false);
        // Wayland compositors own window placement natively; sending saved XWayland coordinates
        // into `SetWindowPos` causes Wine's winex11 driver to unmap borderless fullscreen windows.
        let is_wayland = self
            .linux_compositor
            .is_some_and(LinuxCompositor::is_wayland);
        if is_wayland || !self.config.settings.restore_windows_on_launch {
            spec.virtual_config.window_pos = None;
        }
        if !is_wayland && self.config.settings.restore_window_size {
            if let Some((w, h)) = spec.virtual_config.window_size {
                spec.virtual_config.dwords.insert("0001".into(), w);
                spec.virtual_config.dwords.insert("0002".into(), h);
            }
        } else {
            spec.virtual_config.window_size = None;
        }
        Some((acc, inst, spec))
    }

    fn suspend_social_for_account(&mut self, account_id: &str) {
        if let PolSocialState::SignedIn {
            account_id: ref sid,
            ref pol_id,
            ref updated_at,
            ..
        } = self.social_state
            && sid == account_id
        {
            self.social_state = PolSocialState::InGameSuspended {
                account_id: sid.clone(),
                pol_id: pol_id.clone(),
                updated_at: updated_at.clone(),
            };
        }
    }

    fn pre_sign_in_index(&mut self, idx: usize) {
        let Some(acc) = self.config.accounts.get(idx).cloned() else {
            return;
        };
        if acc.target.is_private() {
            self.logs.warn(
                "engine",
                format!("Pre-sign-in is only supported for Retail PlayOnline accounts ('{}')", acc.name),
            );
            return;
        }
        if !is_valid_pol_id(&acc.pol_id) || !self.vault.has_credentials(&acc.id) {
            self.logs.warn(
                "engine",
                format!("Save a PlayOnline ID and credentials for '{}' before signing in", acc.name),
            );
            return;
        }
        let already_busy = self.sessions.get(&acc.id).is_some_and(|s| {
            s.signed_in
                || matches!(
                    s.lamp,
                    AccountLamp::Game | AccountLamp::Working | AccountLamp::SignedIn | AccountLamp::Code
                )
        });
        if already_busy {
            return;
        }
        if !self.supervisor.has_host(&acc.id)
            && has_live_ffxi_window_for_account(self.linux_compositor, &acc.name)
        {
            let sess = self.sessions.entry(acc.id.clone()).or_default();
            sess.lamp = AccountLamp::Game;
            sess.status_text = "In game (detected)".into();
            sess.external_live = true;
            sess.started_at = Some(Instant::now());
            sess.started_clock = Some(chrono::Local::now().format("%H:%M").to_string());
            self.logs.info(
                "engine",
                format!(
                    "Skipped pre-sign-in for '{}': live FFXI window already detected",
                    acc.name
                ),
            );
            return;
        }
        if self
            .config
            .installations
            .iter()
            .find(|i| i.id == acc.install_id)
            .is_some_and(|inst| self.install_needs_prelaunch_update(inst))
        {
            self.logs.info(
                "updater",
                format!("Skipping pre-sign-in for '{}' while retail install needs update", acc.name),
            );
            return;
        }

        let Some((acc, inst, spec)) = self.build_launch_spec(idx, false, false) else {
            return;
        };
        self.crashed.retain(|c| c.account_id != acc.id);

        let wrapper_host = match self.resolve_wrapper_host(&inst) {
            Ok(host) => host,
            Err(err) => {
                let name = if inst.wrapper == GraphicsWrapper::XIris {
                    "XIris"
                } else {
                    "dgVoodoo2"
                };
                let session = self.sessions.entry(acc.id.clone()).or_default();
                session.lamp = AccountLamp::Error;
                session.status_text = format!("Install {name} in Settings -> Graphics");
                self.logs.error(
                    "graphics",
                    format!("Cannot pre-sign-in '{}' with {name}: {err}", acc.name),
                );
                return;
            }
        };

        let reuse_parked = self.supervisor.has_host(&acc.id)
            && self
                .sessions
                .get(&acc.id)
                .is_some_and(|s| !s.reattached && s.parked && s.host_wrapper == inst.wrapper)
            && acc.hook != HookLayer::Ashita4;

        let res: Result<bool, crate::supervisor::SupervisorError> = if reuse_parked {
            let wire_spec = prepare_wire_spec(spec, &inst);
            self.logs.info(
                "engine",
                format!("Pre-signing in '{}' on warm standby host", acc.name),
            );
            self.supervisor
                .send(&acc.id, HostCommand::Launch(Box::new(wire_spec)))
                .map(|()| false)
        } else {
            let detached_old = self.supervisor.detach_and_sign_out(&acc.id);
            self.supervisor.launch_with_host(
                wrapper_host.as_deref(),
                spec,
                &inst,
                detached_old,
            )
        };

        let session = self.sessions.entry(acc.id.clone()).or_default();
        session.shutdown_requested = false;
        session.parked = false;
        session.reattached = false;
        session.pending_start_after_signin = false;
        match res {
            Ok(used_ashita_cli) => {
                session.bootstrapped_with_ashita = used_ashita_cli;
                session.host_wrapper = inst.wrapper;
                session.pre_signing_in = true;
                session.launch_started_at = Some(Instant::now());
                session.launch_mode_tag = "pre-sign-in-bg";
                session.logged_d3d_milestone = false;
                session.lamp = AccountLamp::Working;
                session.status_text = "Signing in".into();
                self.suspend_social_for_account(&acc.id);
            }
            Err(err) => {
                session.bootstrapped_with_ashita = false;
                session.pre_signing_in = false;
                session.lamp = AccountLamp::Error;
                session.status_text = "Host error".into();
                self.logs
                    .error("supervisor", format!("Pre-sign-in '{}' failed: {err}", acc.name));
            }
        }
    }

    fn sign_out_index(&mut self, idx: usize) {
        let Some(acc) = self.config.accounts.get(idx).cloned() else {
            return;
        };
        self.pending_presigns.retain(|&(i, _)| i != idx);
        let is_signed_or_parked = self.sessions.get(&acc.id).is_some_and(|s| {
            s.signed_in || s.parked || matches!(s.lamp, AccountLamp::SignedIn | AccountLamp::Code)
        });
        if !is_signed_or_parked && !self.supervisor.has_host(&acc.id) {
            return;
        }
        let _ = self.supervisor.send(&acc.id, HostCommand::SignOut);
        if let Some(s) = self.sessions.get_mut(&acc.id) {
            s.shutdown_requested = true;
            s.signed_in = false;
            s.parked = false;
            s.pre_signing_in = false;
            s.pending_start_after_signin = false;
            s.bootstrapped_with_ashita = false;
            s.needs_otp = false;
            s.lamp = AccountLamp::Ready;
            s.status_text = "Ready".into();
        }
        self.logs
            .info("engine", format!("Signing out '{}' from PlayOnline", acc.name));
    }

    fn launch_index(&mut self, idx: usize) {
        let Some(acc_probe) = self.config.accounts.get(idx).cloned() else {
            return;
        };
        if self
            .sessions
            .get(&acc_probe.id)
            .is_some_and(LiveSession::is_live_game)
        {
            return;
        }

        self.pending_presigns.retain(|&(i, _)| i != idx);
        // Stop any active startup page-cache prefetch so it never contends with FFXI `.DAT` reads.
        cancel_startup_prefetch();

        if let ServerTarget::ExternalBootloader { name, exe_path, args } = &acc_probe.target {
            self.launch_external_bootloader(&acc_probe, name, exe_path, args);
            return;
        }

        let has_host = self.supervisor.has_host(&acc_probe.id);
        let prev_ashita_bootstrapped = self
            .sessions
            .get(&acc_probe.id)
            .is_some_and(|s| s.bootstrapped_with_ashita);
        let wants_ashita = acc_probe.hook == HookLayer::Ashita4;
        let ashita_hook_mismatch = has_host && prev_ashita_bootstrapped != wants_ashita;
        let desired_wrapper = self
            .config
            .installations
            .iter()
            .find(|i| i.id == acc_probe.install_id)
            .map(|i| i.wrapper)
            .unwrap_or_default();
        let prev_wrapper = self.sessions.get(&acc_probe.id).map(|s| s.host_wrapper);
        let wrapper_mismatch = has_host && prev_wrapper != Some(desired_wrapper);
        let host_mismatch = ashita_hook_mismatch || wrapper_mismatch;
        let is_pre_signing = has_host
            && !host_mismatch
            && self
                .sessions
                .get(&acc_probe.id)
                .is_some_and(|s| s.pre_signing_in);
        if is_pre_signing {
            if let Some(sess) = self.sessions.get_mut(&acc_probe.id) {
                sess.pre_signing_in = false;
                sess.pending_start_after_signin = true;
                sess.launch_mode_tag = "cold";
                sess.status_text = "Starting game".into();
            }
            self.logs.info(
                "engine",
                format!(
                    "Queued immediate FFXI start for '{}' once pre-sign-in finishes",
                    acc_probe.name
                ),
            );
            return;
        }
        let is_reattached = self
            .sessions
            .get(&acc_probe.id)
            .is_some_and(|s| s.reattached);
        let already_signed_in = has_host
            && !is_reattached
            && !host_mismatch
            && self
                .sessions
                .get(&acc_probe.id)
                .is_some_and(|s| s.signed_in || s.lamp == AccountLamp::SignedIn);
        let is_parked = has_host
            && !is_reattached
            && !already_signed_in
            && !host_mismatch
            && self.sessions.get(&acc_probe.id).is_some_and(|s| s.parked);

        let Some((acc, inst, spec)) = self.build_launch_spec(idx, true, already_signed_in) else {
            return;
        };
        self.crashed.retain(|c| c.account_id != acc.id);

        if self.config.settings.launch_companions
            && !self.config.settings.companion_programs.is_empty()
        {
            companion::start_companions(&self.config.settings.companion_programs, &self.logs);
        }

        let wrapper_host = match self.resolve_wrapper_host(&inst) {
            Ok(host) => host,
            Err(err) => {
                let name = if inst.wrapper == GraphicsWrapper::XIris {
                    "XIris"
                } else {
                    "dgVoodoo2"
                };
                let session = self.sessions.entry(acc.id.clone()).or_default();
                session.lamp = AccountLamp::Error;
                session.status_text = format!("Install {name} in Settings -> Graphics");
                self.logs.error(
                    "graphics",
                    format!("Cannot launch '{}' with {name}: {err}", acc.name),
                );
                return;
            }
        };

        let res: Result<bool, crate::supervisor::SupervisorError> = if already_signed_in {
            let wire_spec = prepare_wire_spec(spec, &inst);
            self.logs.info(
                "engine",
                format!(
                    "Instant launch: entering FFXI from live PlayOnline session for '{}'",
                    acc.name
                ),
            );
            self.supervisor
                .send(&acc.id, HostCommand::StartGame(Box::new(wire_spec)))
                .map(|()| prev_ashita_bootstrapped)
        } else if is_parked && acc.hook != HookLayer::Ashita4 {
            let wire_spec = prepare_wire_spec(spec, &inst);
            self.logs.info(
                "engine",
                format!("Launching '{}' on warm standby host (0ms process spawn)", acc.name),
            );
            self.supervisor
                .send(&acc.id, HostCommand::Launch(Box::new(wire_spec)))
                .map(|()| false)
        } else {
            let detached_old = if has_host {
                if ashita_hook_mismatch {
                    self.logs.info(
                        "engine",
                        format!(
                            "Hook changed to {} — restarting '{}' host cleanly",
                            acc.hook.label(),
                            acc.name
                        ),
                    );
                } else if wrapper_mismatch {
                    self.logs.info(
                        "graphics",
                        format!(
                            "Graphics wrapper changed to {} — restarting '{}' host cleanly",
                            inst.wrapper.label(),
                            acc.name
                        ),
                    );
                }
                self.supervisor.detach_and_sign_out(&acc.id)
            } else {
                false
            };
            self.supervisor
                .launch_with_host(wrapper_host.as_deref(), spec, &inst, detached_old)
        };

        let session = self.sessions.entry(acc.id.clone()).or_default();
        session.shutdown_requested = false;
        session.parked = false;
        session.signed_in = false;
        session.pre_signing_in = false;
        session.reattached = false;
        session.pending_start_after_signin = false;
        match res {
            Ok(used_ashita_cli) => {
                session.bootstrapped_with_ashita = used_ashita_cli;
                session.host_wrapper = inst.wrapper;
                session.launch_started_at = Some(Instant::now());
                session.launch_mode_tag = if already_signed_in {
                    "pre-signed-in"
                } else if is_parked && acc.hook != HookLayer::Ashita4 {
                    "warm-standby"
                } else {
                    "cold"
                };
                session.logged_d3d_milestone = false;
                session.lamp = AccountLamp::Working;
                session.status_text = if already_signed_in {
                    "Starting game".into()
                } else {
                    "Starting".into()
                };
                self.suspend_social_for_account(&acc.id);
            }
            Err(err) => {
                session.bootstrapped_with_ashita = false;
                session.lamp = AccountLamp::Error;
                session.status_text = "Host error".into();
                self.logs
                    .error("supervisor", format!("Launch '{}' failed: {err}", acc.name));
            }
        }
    }

    fn install_exists_on_disk(inst: &Installation) -> bool {
        std::path::Path::new(&inst.ffxi_dir).is_dir() && std::path::Path::new(&inst.pol_dir).is_dir()
    }

    fn install_needs_prelaunch_update(&self, inst: &Installation) -> bool {
        if inst.patch_locked || !Self::install_exists_on_disk(inst) {
            return false;
        }
        if !has_patch_ver_files(inst) {
            return true;
        }
        match self.install_update_status.get(&inst.id) {
            Some(InstallUpdateStatus::UpToDate { .. }) => false,
            Some(InstallUpdateStatus::Error(_)) => false,
            Some(InstallUpdateStatus::UpdateAvailable { .. })
            | Some(InstallUpdateStatus::Checking)
            | Some(InstallUpdateStatus::Unknown)
            | None => true,
        }
    }

    fn picked_retail_needs_update(&self) -> bool {
        self.config.accounts.iter().any(|acc| {
            if !acc.checked || acc.target.is_private() {
                return false;
            }
            let Some(inst) = self
                .config
                .installations
                .iter()
                .find(|i| i.id == acc.install_id)
            else {
                return false;
            };
            if inst.patch_locked
                || !self
                    .cached_install_exists
                    .get(&inst.id)
                    .copied()
                    .unwrap_or(false)
            {
                return false;
            }
            !self
                .cached_install_has_patch_ver
                .get(&inst.id)
                .copied()
                .unwrap_or(false)
                || self
                    .install_update_status
                    .get(&inst.id)
                    .is_some_and(InstallUpdateStatus::needs_update)
        })
    }

    /// Starts an `ExternalBootloader` account's loader (`bootloader`) instead of a Crystal host.
    /// The session is external: it ends when the loader's process exits.
    fn launch_external_bootloader(
        &mut self,
        acc: &AccountProfile,
        name: &str,
        exe_path: &str,
        args: &[String],
    ) {
        let ffxi_dir = self
            .config
            .installations
            .iter()
            .find(|i| i.id == acc.install_id)
            .map(|i| PathBuf::from(&i.ffxi_dir));
        let result = match &ffxi_dir {
            None => Err(format!("Installation '{}' is missing", acc.install_id)),
            Some(dir) => {
                let exe = crate::bootloader::resolve(exe_path, dir);
                if exe.is_file() {
                    let work_dir = exe.parent().map_or_else(|| dir.clone(), Path::to_path_buf);
                    crate::bootloader::start(&exe, args, &work_dir)
                } else {
                    Err(format!("{} was not found", exe.display()))
                }
            }
        };
        let session = self.sessions.entry(acc.id.clone()).or_default();
        match result {
            Ok(pid) => {
                session.lamp = AccountLamp::Game;
                session.status_text = format!("In game through {name}");
                session.external_live = true;
                session.external_pid = Some(pid);
                session.shutdown_requested = false;
                session.parked = false;
                session.signed_in = false;
                session.pre_signing_in = false;
                session.reattached = false;
                session.launch_started_at = Some(Instant::now());
                session.started_at = Some(Instant::now());
                session.started_clock = Some(chrono::Local::now().format("%H:%M").to_string());
                self.logs.info(
                    "engine",
                    format!("Started '{}' through external bootloader {name} (pid {pid})", acc.name),
                );
            }
            Err(err) => {
                session.lamp = AccountLamp::Error;
                session.status_text = err.clone();
                self.logs.error(
                    "engine",
                    format!("Cannot start '{}' through {name}: {err}", acc.name),
                );
            }
        }
    }

    fn request_launch_indices(&mut self, indices: Vec<usize>) {
        let mut ready_now = Vec::new();
        let mut gated: BTreeMap<String, Vec<usize>> = BTreeMap::new();

        for idx in indices {
            let Some(acc) = self.config.accounts.get(idx) else {
                continue;
            };
            if self
                .sessions
                .get(&acc.id)
                .is_some_and(LiveSession::is_live_game)
            {
                continue;
            }
            let needs_gate = !acc.target.is_private()
                && self
                    .config
                    .installations
                    .iter()
                    .find(|i| i.id == acc.install_id)
                    .is_some_and(|inst| self.install_needs_prelaunch_update(inst));
            if needs_gate {
                gated.entry(acc.install_id.clone()).or_default().push(idx);
            } else {
                ready_now.push(idx);
            }
        }

        for idx in ready_now {
            self.launch_index(idx);
        }

        if let Some((inst_id, queued)) = gated.into_iter().next() {
            self.start_retail_update(inst_id, queued);
        }
    }

    fn spawn_retail_update_checks(&mut self) {
        let retail_installs: Vec<Installation> = self
            .config
            .installations
            .iter()
            .filter(|i| !i.patch_locked && Self::install_exists_on_disk(i))
            .cloned()
            .collect();
        if retail_installs.is_empty() {
            return;
        }
        for inst in &retail_installs {
            self.install_update_status
                .insert(inst.id.clone(), InstallUpdateStatus::Checking);
        }
        let tx = self.update_status_tx.clone();
        std::thread::Builder::new()
            .name("crystal-polp-check".into())
            .spawn(move || {
                for inst in retail_installs {
                    let status = match check_retail_updates(&inst) {
                        Ok(s) => s,
                        Err(err) => InstallUpdateStatus::Error(err.to_string()),
                    };
                    let _ = tx.send((inst.id, status));
                }
            })
            .ok();
    }

    fn start_retail_update(&mut self, inst_id: String, launch_after: Vec<usize>) {
        self.start_retail_job(inst_id, launch_after, false);
    }

    fn start_retail_job(&mut self, inst_id: String, launch_after: Vec<usize>, force_repair: bool) {
        if self.update_job.as_ref().is_some_and(|j| j.active) {
            if !launch_after.is_empty() {
                let entry = self
                    .pending_launch_after_update
                    .entry(inst_id)
                    .or_default();
                for idx in launch_after {
                    if !entry.contains(&idx) {
                        entry.push(idx);
                    }
                    if let Some(acc) = self.config.accounts.get(idx) {
                        let sess = self.sessions.entry(acc.id.clone()).or_default();
                        sess.lamp = AccountLamp::Working;
                        sess.status_text = "Updating…".into();
                    }
                }
            } else {
                self.logs
                    .warn("updater", "An update or verification job is already running");
            }
            return;
        }

        let Some(inst) = self
            .config
            .installations
            .iter()
            .find(|i| i.id == inst_id)
            .cloned()
        else {
            self.logs
                .error("updater", format!("Installation '{inst_id}' not found"));
            return;
        };
        if inst.patch_locked {
            self.logs.warn(
                "updater",
                format!("Blocked Retail update on patch-locked install '{}'", inst.name),
            );
            return;
        }

        // Refuse to overwrite files while any account on this installation is currently in-game.
        // Background pre-sign-in / warm-standby / OTP-waiting hosts are stopped cleanly below.
        let active_on_install = self.config.accounts.iter().any(|a| {
            a.install_id == inst.id
                && self.sessions.get(&a.id).is_some_and(|s| {
                    s.is_live_game() && !s.status_text.starts_with("Updating")
                })
        });
        if active_on_install {
            self.logs.warn(
                "updater",
                format!(
                    "Close running FFXI windows using '{}' before updating",
                    inst.name
                ),
            );
            return;
        }

        // Release any warm-standby or pre-signed-in idle hosts so Windows never holds a DLL lock while patching.
        self.sign_out_idle_hosts_for_install(&inst.id);

        let known_needs_patch = !has_patch_ver_files(&inst)
            || self
                .install_update_status
                .get(&inst.id)
                .is_some_and(InstallUpdateStatus::needs_update);
        if self.config.settings.backup_before_update && known_needs_patch {
            let ffxi_dirs = vec![PathBuf::from(&inst.ffxi_dir)];
            let hook_dirs = self.resolved_hook_dirs();
            let keep = self.config.settings.backup_keep_count as usize;
            if let Ok(rec) = create_backup(&self.data_dir, &ffxi_dirs, &hook_dirs, "Before update", keep) {
                self.logs.info(
                    "backups",
                    format!(
                        "Auto-backed up user files before update ({} files, {})",
                        rec.file_count,
                        rec.size_label()
                    ),
                );
                self.backups = list_backups(&self.data_dir);
            }
        }

        if !launch_after.is_empty() {
            for &idx in &launch_after {
                if let Some(acc) = self.config.accounts.get(idx) {
                    let sess = self.sessions.entry(acc.id.clone()).or_default();
                    sess.lamp = AccountLamp::Working;
                    sess.status_text = "Updating…".into();
                }
            }
            self.pending_launch_after_update
                .insert(inst.id.clone(), launch_after);
        }

        self.install_update_status
            .insert(inst.id.clone(), InstallUpdateStatus::Checking);
        self.update_cancel
            .store(false, std::sync::atomic::Ordering::Release);
        self.update_job = Some(UpdateJobProgress {
            install_id: inst.id.clone(),
            install_name: inst.name.clone(),
            active: true,
            step: "Connecting to PlayOnline patch server…".into(),
            current_file: String::new(),
            checked: 0,
            total: 0,
            ok_count: 0,
            missing_count: 0,
            mismatch_count: 0,
            bytes_done: 0,
            bytes_total: 0,
            speed_bps: 0,
            percent: 1,
            succeeded: false,
            summary: None,
        });

        let cancel = std::sync::Arc::clone(&self.update_cancel);
        let tx = self.update_tx.clone();
        let status_tx = self.update_status_tx.clone();
        let logs = self.logs.clone();
        let label = if force_repair { "repair" } else { "auto-update" };
        self.logs.info(
            "updater",
            format!("Starting native POLP {label} for '{}'", inst.name),
        );
        std::thread::Builder::new()
            .name("crystal-polp-updater".into())
            .spawn(move || {
                let res = if force_repair {
                    run_retail_polp_repair(&inst, cancel, tx.clone())
                } else {
                    run_retail_polp_update(&inst, cancel, tx.clone())
                };
                match res {
                    Ok(status) => {
                        let _ = status_tx.send((inst.id, status));
                    }
                Err(UpdaterError::Cancelled) => {
                    let _ = tx.send(UpdateJobProgress {
                        install_id: inst.id.clone(),
                        install_name: inst.name.clone(),
                        active: false,
                        step: "Update cancelled".into(),
                        current_file: String::new(),
                        checked: 0,
                        total: 0,
                        ok_count: 0,
                        missing_count: 0,
                        mismatch_count: 0,
                        bytes_done: 0,
                        bytes_total: 0,
                        speed_bps: 0,
                        percent: 0,
                        succeeded: false,
                        summary: Some("Update cancelled".into()),
                    });
                    let _ = status_tx.send((inst.id, InstallUpdateStatus::Unknown));
                }
                Err(err) => {
                    let msg = err.to_string();
                    logs.error("updater", format!("Auto-update failed: {msg}"));
                    let _ = tx.send(UpdateJobProgress {
                        install_id: inst.id.clone(),
                        install_name: inst.name.clone(),
                        active: false,
                        step: "Update failed".into(),
                        current_file: String::new(),
                        checked: 0,
                        total: 0,
                        ok_count: 0,
                        missing_count: 0,
                        mismatch_count: 0,
                        bytes_done: 0,
                        bytes_total: 0,
                        speed_bps: 0,
                        percent: 0,
                        succeeded: false,
                        summary: Some(format!("Update failed: {msg}")),
                    });
                    let _ = status_tx.send((inst.id, InstallUpdateStatus::Error(msg)));
                }
                }
            })
            .ok();
    }

    fn spawn_news_fetch(&mut self) {
        self.news_loading = true;
        let tx = self.news_tx.clone();
        let logs = self.logs.clone();
        std::thread::Builder::new()
            .name("crystal-pol-news".into())
            .spawn(move || match fetch_live_pol_news() {
                Ok(items) => {
                    logs.info(
                        "news",
                        format!("Fetched {} live PlayOnline headlines", items.len()),
                    );
                    let _ = tx.send(items);
                }
                Err(err) => {
                    logs.warn("news", format!("PlayOnline RSS offline fallback: {err}"));
                    let _ = tx.send(Vec::new());
                }
            })
            .ok();
    }

    fn apply_import_bundle(&mut self, bundle: ImportBundle) {
        let source = bundle.source_name;
        let summary = apply_bundle_to_state(&mut self.config, &mut self.vault, bundle);
        if summary.replaced_starter {
            self.selected_account = 0;
        }
        self.config.settings.language.activate();
        if summary.hotkeys_updated {
            self.hotkeys
                .apply(self.config.settings.global_hotkeys, &self.config.settings.hotkeys);
        }
        if summary.enable_start_with_windows {
            let _ = windows_desktop::set_start_with_windows(true);
            self.config.settings.start_with_windows = windows_desktop::starts_with_windows();
        }

        self.refresh_hook_profiles();
        self.save_config();
        self.refresh_fs_probe_cache();
        if let Err(err) = self.vault.save(&self.data_dir) {
            self.logs
                .error("vault", format!("Failed to save imported vault: {err}"));
        }
        if source == "PlayOnline Viewer" && summary.needs_se_password {
            self.logs.info(
                "import",
                format!(
                    "Imported from {source} (read-only): {} added, {} updated — open an account drawer to enter its Square Enix password",
                    summary.added, summary.updated
                ),
            );
        } else {
            self.logs.info(
                "import",
                format!(
                    "Imported from {source} (read-only): {} added, {} updated, {} group(s), {} TOTP sealed in OS vault",
                    summary.added, summary.updated, summary.groups_added, summary.totp_count
                ),
            );
        }
    }

    fn save_config(&mut self) {
        self.pending_layout_save_due = None;
        if let Some(ref err) = self.config_load_error {
            self.logs.warn(
                "config",
                format!("Skipping crystal.toml write because startup load failed: {err}"),
            );
            return;
        }
        if let Err(err) = self.config.save(&self.data_dir) {
            self.logs
                .error("config", format!("Failed to save crystal.toml: {err}"));
        }
    }

    fn apply_account_selection_filter(&mut self, filter: AccountSelectionFilter, additive: bool) {
        for acc in &mut self.config.accounts {
            let sess = self.sessions.get(&acc.id);
            let is_live = sess.is_some_and(|s| s.is_live_game());
            let is_signed_in = sess.is_some_and(|s| s.signed_in || s.lamp == AccountLamp::SignedIn);
            let matched = match filter {
                AccountSelectionFilter::All => true,
                AccountSelectionFilter::None => false,
                AccountSelectionFilter::Invert => !acc.checked,
                AccountSelectionFilter::InGame => is_live,
                AccountSelectionFilter::Ready => !is_live,
                AccountSelectionFilter::SignedIn => is_signed_in,
                AccountSelectionFilter::NotSignedIn => !is_signed_in && !is_live,
            };
            acc.checked = if additive && !matches!(filter, AccountSelectionFilter::None) {
                acc.checked || matched
            } else {
                matched
            };
        }
        self.save_config();
    }

    fn sync_discord_presence(&self) {
        if !self.config.settings.discord_rpc {
            self.discord_worker.disable();
            return;
        }
        let running = self
            .sessions
            .values()
            .filter(|s| s.is_live_game())
            .count();
        let snap = PresenceSnapshot {
            running_accounts: running,
            active_label: self
                .config
                .accounts
                .get(self.selected_account)
                .map(|a| a.name.clone()),
            privacy_mode: self.config.settings.privacy_mode,
        };
        self.discord_worker.update(snap);
    }

    fn is_account_running(&self, account_id: &str) -> bool {
        self.sessions.get(account_id).is_some_and(|s| {
            matches!(s.lamp, AccountLamp::Game | AccountLamp::Working | AccountLamp::Code)
        })
    }

    fn save_social_store(&self) {
        if let Some(acc_id) = self
            .social_state
            .account_id()
            .or(self.social_account_id.as_deref())
        {
            let _ = self.social_store.save(&self.data_dir, acc_id);
        }
    }

    fn start_social_sign_in(&mut self, account_id: &str, otp: Option<String>) {
        let Some(acc) = self.config.accounts.iter().find(|a| a.id == account_id).cloned() else {
            self.social_state = PolSocialState::Error {
                account_id: account_id.to_string(),
                message: "Selected account was not found.".into(),
            };
            return;
        };
        if acc.target.is_private() {
            self.social_state = PolSocialState::Error {
                account_id: acc.id,
                message: "PlayOnline friends is only available for Retail PlayOnline accounts.".into(),
            };
            return;
        }
        let pol_id = acc.pol_id.trim().to_ascii_uppercase();
        if !is_valid_pol_id(&pol_id) {
            self.social_state = PolSocialState::Error {
                account_id: acc.id,
                message: "Configure a valid 8-character PlayOnline ID (e.g. ABCD1234) in the account editor.".into(),
            };
            return;
        }
        let has_creds = self.vault.has_credentials(&acc.id);
        if !has_creds {
            self.social_state = PolSocialState::Error {
                account_id: acc.id,
                message: "Save PlayOnline & Square Enix credentials in the account editor before signing in.".into(),
            };
            return;
        }
        let _otp_clean = otp.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());

        // If FFXI is already running for this account, load cached social data directly in
        // read-only InGameSuspended state without opening a competing PlayOnline connection.
        if self.is_account_running(&acc.id) {
            let mut store = PolSocialStore::load_or_default(&self.data_dir, &acc.id);
            store.recompute_friend_unreads();
            self.social_store = store;
            self.social_state = PolSocialState::InGameSuspended {
                account_id: acc.id,
                pol_id,
                updated_at: chrono::Local::now().format("%H:%M:%S").to_string(),
            };
            return;
        }

        self.social_state = PolSocialState::Connecting {
            account_id: acc.id.clone(),
        };
        let tx = self.social_tx.clone();
        let data_dir = self.data_dir.clone();
        let acc_id = acc.id.clone();
        std::thread::Builder::new()
            .name("crystal-pol-social".into())
            .spawn(move || match probe_playonline_endpoint() {
                Ok(endpoint_note) => {
                    let store = PolSocialStore::load_or_default(&data_dir, &acc_id);
                    let updated_at = chrono::Local::now().format("%H:%M:%S").to_string();
                    let _ = tx.send(SocialWorkerResult::Connected {
                        account_id: acc_id,
                        pol_id,
                        endpoint_note,
                        updated_at,
                        store,
                    });
                }
                Err(message) => {
                    let _ = tx.send(SocialWorkerResult::Failed {
                        account_id: acc_id,
                        message,
                    });
                }
            })
            .ok();
    }

    fn build_social_snapshot(&self, masked: bool, sensitive: &[String]) -> SocialSnapshot {
        let mut handle_map: HashMap<String, String> = HashMap::new();
        let friends: Vec<FriendEntry> = self
            .social_store
            .friends
            .iter()
            .enumerate()
            .map(|(i, f)| {
                if masked {
                    let alias = format!("Friend {}", i + 1);
                    handle_map.insert(f.handle.to_ascii_lowercase(), alias.clone());
                    let safe_id = if f.id.is_empty() || f.id.eq_ignore_ascii_case(&f.handle) {
                        opaque_social_id("pol-fr", &f.handle)
                    } else {
                        f.id.clone()
                    };
                    FriendEntry {
                        id: safe_id,
                        handle: alias,
                        character: f.character.as_ref().map(|_| format!("Character {}", i + 1)),
                        world: "Hidden".into(),
                        area: if f.area.is_empty() {
                            String::new()
                        } else {
                            "Hidden".into()
                        },
                        status: f.status,
                        unread_count: f.unread_count,
                        avatar_hue: f.avatar_hue,
                    }
                } else {
                    f.clone()
                }
            })
            .collect();

        let messages: Vec<MailMessage> = self
            .social_store
            .messages
            .iter()
            .map(|m| {
                if masked {
                    let peer = handle_map
                        .get(&m.peer_handle.to_ascii_lowercase())
                        .cloned()
                        .unwrap_or_else(|| "PlayOnline User".into());
                    MailMessage {
                        id: m.id.clone(),
                        peer_handle: peer,
                        from_me: m.from_me,
                        subject: if m.subject.is_empty() {
                            String::new()
                        } else {
                            "Hidden subject".into()
                        },
                        body: "Message hidden while privacy mode is active.".into(),
                        timestamp: m.timestamp.clone(),
                        day_group: m.day_group.clone(),
                        folder: m.folder,
                        unread: m.unread,
                    }
                } else {
                    m.clone()
                }
            })
            .collect();

        let blocked: Vec<BlockedEntry> = self
            .social_store
            .blocked
            .iter()
            .enumerate()
            .map(|(i, b)| {
                if masked {
                    let safe_id = if b.id.is_empty() || b.id.eq_ignore_ascii_case(&b.handle) {
                        opaque_social_id("pol-blk", &b.handle)
                    } else {
                        b.id.clone()
                    };
                    BlockedEntry {
                        id: safe_id,
                        handle: format!("Blocked {}", i + 1),
                        avatar_hue: b.avatar_hue,
                    }
                } else {
                    b.clone()
                }
            })
            .collect();

        let online_count = friends.iter().filter(|f| f.status.is_online()).count();
        let unread_count = if self.social_state.is_authenticated() {
            self.social_store.unread_inbox_count()
        } else {
            0
        };
        let state = if masked {
            match &self.social_state {
                PolSocialState::SignedIn {
                    account_id,
                    updated_at,
                    endpoint_note,
                    ..
                } => PolSocialState::SignedIn {
                    account_id: account_id.clone(),
                    pol_id: "••••••••".into(),
                    updated_at: updated_at.clone(),
                    endpoint_note: sanitize_log_text(endpoint_note, sensitive),
                },
                PolSocialState::InGameSuspended {
                    account_id,
                    updated_at,
                    ..
                } => PolSocialState::InGameSuspended {
                    account_id: account_id.clone(),
                    pol_id: "••••••••".into(),
                    updated_at: updated_at.clone(),
                },
                PolSocialState::Error {
                    account_id,
                    message,
                } => PolSocialState::Error {
                    account_id: account_id.clone(),
                    message: sanitize_log_text(message, sensitive),
                },
                other => other.clone(),
            }
        } else {
            self.social_state.clone()
        };

        SocialSnapshot {
            state,
            selected_account_id: self.social_account_id.clone(),
            presence: self.social_store.presence,
            apply_to_groups: self.social_store.apply_to_groups,
            auto_away_mins: self.social_store.auto_away_mins,
            friends,
            messages,
            blocked,
            unread_count,
            online_count,
        }
    }

    fn reset_updating_sessions(&mut self, indices: &[usize]) {
        for &idx in indices {
            if let Some(acc) = self.config.accounts.get(idx)
                && let Some(sess) = self.sessions.get_mut(&acc.id)
                && sess.status_text.starts_with("Updating")
            {
                sess.lamp = AccountLamp::Ready;
                sess.status_text = "Ready".into();
            }
        }
    }

    fn apply_hotkey_binding(&mut self, kind: &str, action: &HotkeyAction, label: &str) {
        self.hotkeys.apply(
            self.config.settings.global_hotkeys,
            &self.config.settings.hotkeys,
        );
        self.logs
            .info("hotkeys", format!("{kind} binding {action:?} -> {label}"));
        self.save_config();
    }

    fn ready_retail_install_ids(&self) -> Vec<String> {
        self.config
            .installations
            .iter()
            .filter(|i| {
                !i.patch_locked
                    && !self
                        .install_update_status
                        .get(&i.id)
                        .is_some_and(InstallUpdateStatus::needs_update)
            })
            .map(|i| i.id.clone())
            .collect()
    }

    fn clear_pending_window_rects(&mut self) {
        for s in self.sessions.values_mut() {
            s.pending_window_rect = None;
        }
        self.last_wayland_remember_poll = Instant::now();
    }

    fn apply_layout_change(&mut self, update: impl FnOnce(&mut crate::config::AppSettings)) {
        self.capture_layout_undo();
        update(&mut self.config.settings);
        self.apply_preset_to_accounts();
        self.clear_pending_window_rects();
        self.save_config();
        if !self.running_account_indices().is_empty() {
            self.auto_tile_running();
        }
    }

    fn apply_account_group(&mut self, group_id: &str, additive: bool) {
        if let Some(grp) = self.config.groups.iter().find(|g| g.id == group_id).cloned() {
            for acc in &mut self.config.accounts {
                let in_group = grp.account_ids.iter().any(|id| id == &acc.id);
                if additive {
                    if in_group {
                        acc.checked = true;
                    }
                } else {
                    acc.checked = in_group;
                }
            }
            self.save_config();
        }
    }

    fn run_dir_import<E: std::fmt::Display>(
        &mut self,
        label: &str,
        missing_msg: &str,
        dir: Option<PathBuf>,
        loader: impl FnOnce(&std::path::Path) -> Result<ImportBundle, E>,
    ) {
        match dir {
            Some(d) => match loader(&d) {
                Ok(bundle) => self.apply_import_bundle(bundle),
                Err(err) => self.logs.error("import", format!("{label} import failed: {err}")),
            },
            None => self.logs.warn("import", missing_msg),
        }
    }

    fn backup_targets(&self) -> (Vec<PathBuf>, Vec<PathBuf>, usize) {
        let ffxi_dirs = self
            .config
            .installations
            .iter()
            .map(|i| PathBuf::from(&i.ffxi_dir))
            .collect();
        let hook_dirs = self.resolved_hook_dirs();
        let keep = self.config.settings.backup_keep_count as usize;
        (ffxi_dirs, hook_dirs, keep)
    }

    fn refresh_installer_status(&mut self) {
        self.installer_status = probe_local_installer(
            self.installer_region,
            self.config.settings.installer_dir.as_deref(),
            self.config.settings.install_prefix_dir.as_deref(),
        );
    }

    fn spawn_installer_job<T, F>(
        &mut self,
        thread_name: &str,
        log_msg: String,
        parts_total: usize,
        cancelled_step: &'static str,
        err_step: &'static str,
        job: F,
    ) where
        F: FnOnce(
                std::sync::Arc<std::sync::atomic::AtomicBool>,
                std::sync::mpsc::Sender<InstallJobProgress>,
            ) -> Result<T, InstallerError>
            + Send
            + 'static,
    {
        if self.install_job.as_ref().is_some_and(|j| j.active) {
            self.logs
                .warn("installer", "An official installer task is already running");
            return;
        }
        let region = self.installer_region;
        self.install_cancel
            .store(false, std::sync::atomic::Ordering::Release);
        let cancel = std::sync::Arc::clone(&self.install_cancel);
        let tx = self.install_tx.clone();
        self.logs.info("installer", log_msg);
        std::thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || {
                if let Err(err) = job(cancel, tx.clone()) {
                    let (stage, step) = if matches!(err, InstallerError::Cancelled)
                        && cancelled_step != err_step
                    {
                        (InstallStage::Cancelled, cancelled_step)
                    } else {
                        (InstallStage::Error, err_step)
                    };
                    let _ = tx.send(InstallJobProgress {
                        region,
                        stage,
                        active: false,
                        percent: 0,
                        step: step.into(),
                        detail: err.to_string(),
                        parts_done: 0,
                        parts_total,
                        bytes_done: 0,
                        bytes_total: 0,
                        part_percents: Vec::new(),
                        rescan_installs: false,
                    });
                }
            })
            .ok();
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_tool_job<T, F>(
        &mut self,
        tool_name: &'static str,
        thread_name: &str,
        initial_pct: u8,
        initial_step: &str,
        initial_detail: String,
        log_msg: String,
        cancelled_step: &'static str,
        err_step: &'static str,
        job: F,
    ) where
        F: FnOnce(
                std::sync::Arc<std::sync::atomic::AtomicBool>,
                std::sync::mpsc::Sender<ToolInstallProgress>,
            ) -> Result<T, InstallerError>
            + Send
            + 'static,
    {
        if self.tool_install_job.as_ref().is_some_and(|j| j.active) {
            self.logs
                .warn("tools", "A launch-tool task is already running");
            return;
        }
        self.tool_install_cancel
            .store(false, std::sync::atomic::Ordering::Release);
        let cancel = std::sync::Arc::clone(&self.tool_install_cancel);
        let tx = self.tool_install_tx.clone();
        self.tool_install_job = Some(tool_progress(
            tool_name,
            true,
            initial_pct,
            initial_step,
            initial_detail,
        ));
        self.logs.info("tools", log_msg);
        std::thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || {
                if let Err(err) = job(cancel, tx.clone()) {
                    let step = match err {
                        InstallerError::Cancelled => cancelled_step,
                        _ => err_step,
                    };
                    let _ = tx.send(tool_progress(
                        tool_name,
                        false,
                        0,
                        step,
                        err.to_string(),
                    ));
                }
            })
            .ok();
    }
}

fn drain_due<T: Clone>(items: &mut Vec<(T, Instant)>, now: Instant) -> Vec<T> {
    let mut ready = Vec::new();
    items.retain(|(item, due)| {
        if now >= *due {
            ready.push(item.clone());
            false
        } else {
            true
        }
    });
    ready
}

fn record_account_playtime(
    config: &mut LauncherConfig,
    data_dir: &std::path::Path,
    account_id: &str,
    elapsed: u64,
) {
    if !config.settings.record_playtime {
        return;
    }
    let now_stamp = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
    if let Some(acc) = config.accounts.iter_mut().find(|a| a.id == account_id) {
        acc.playtime_secs = acc.playtime_secs.saturating_add(elapsed);
        acc.sessions_count = acc.sessions_count.saturating_add(1);
        acc.last_played = Some(now_stamp);
    }
    let _ = config.save(data_dir);
}

fn vault_totp_key_and_secret(vault: &CredentialVault, account_id: &str) -> Option<(String, String)> {
    let creds = vault.get(account_id)?;
    let secret = creds.totp_secret.as_deref()?.trim();
    if secret.is_empty() {
        return None;
    }
    let key_id = if creds.se_id.trim().is_empty() {
        account_id.to_string()
    } else {
        creds.se_id.clone()
    };
    Some((key_id, secret.to_string()))
}

fn remember_window_rect_in_memory(
    config: &mut LauncherConfig,
    acc_idx: usize,
    rx: i32,
    ry: i32,
    rw: u32,
    rh: u32,
) -> bool {
    let acc = &mut config.accounts[acc_idx];
    let win_mode = acc.virtual_config.dwords.get("0034").copied().unwrap_or(3);
    if win_mode != 0
        && (acc.virtual_config.window_pos != Some((rx, ry))
            || acc.virtual_config.window_size != Some((rw, rh)))
    {
        acc.virtual_config.window_pos = Some((rx, ry));
        acc.virtual_config.window_size = Some((rw, rh));
        true
    } else {
        false
    }
}

fn ensure_and_open_dir(dir: &std::path::Path) {
    let _ = std::fs::create_dir_all(dir);
    open_folder_in_shell(dir);
}

fn resolve_custom_tool_path(
    raw: Option<String>,
    dll_name: &str,
    exe_name: &str,
) -> Option<String> {
    raw.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        let p = PathBuf::from(trimmed);
        let dll_os = std::ffi::OsStr::new(dll_name);
        let exe_os = std::ffi::OsStr::new(exe_name);
        if p.is_dir() {
            let dll = crate::util::join_case_insensitive(&p, dll_os);
            if dll.is_file() {
                return Some(dll.to_string_lossy().into_owned());
            }
            if crate::util::join_case_insensitive(&p, exe_os).is_file() {
                return Some(p.join(dll_name).to_string_lossy().into_owned());
            }
            return None;
        }
        if p.is_file() {
            if p.file_name()
                .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(dll_name))
            {
                return Some(p.to_string_lossy().into_owned());
            }
            if let Some(parent) = p.parent() {
                let dll = crate::util::join_case_insensitive(parent, dll_os);
                if dll.is_file() {
                    return Some(dll.to_string_lossy().into_owned());
                }
                if p.file_name()
                    .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(exe_name))
                {
                    return Some(parent.join(dll_name).to_string_lossy().into_owned());
                }
            }
        }
        None
    })
}

fn normalize_proton_runner_override(raw: Option<String>) -> Option<String> {
    let trimmed = raw?.trim().to_string();
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(&trimmed);
    if path.is_file() {
        let fname = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if fname.eq_ignore_ascii_case("proton")
            && let Some(parent) = path.parent()
        {
            return Some(parent.to_string_lossy().into_owned());
        }
    }
    Some(trimmed)
}

fn dir_has_ffxi_dlls(dir: &std::path::Path) -> bool {
    dir.is_dir()
        && (crate::util::join_case_insensitive(dir, std::ffi::OsStr::new("FFXiMain.dll")).is_file()
            || crate::util::join_case_insensitive(dir, std::ffi::OsStr::new("FFXi.dll")).is_file())
}

fn resolve_custom_game_dirs(
    selected: &std::path::Path,
) -> Result<(PathBuf, PathBuf, Region, Option<String>), String> {
    let base = if selected.is_file() {
        selected.parent().unwrap_or(selected)
    } else {
        selected
    };
    if !base.exists() {
        return Err(format!(
            "Selected game folder does not exist: {}",
            selected.display()
        ));
    }

    let mut candidates = vec![
        base.to_path_buf(),
        base.join("FINAL FANTASY XI"),
        base.join("SquareEnix").join("FINAL FANTASY XI"),
        base.join("PlayOnline")
            .join("SquareEnix")
            .join("FINAL FANTASY XI"),
        base.join("PlayOnlineUS")
            .join("SquareEnix")
            .join("FINAL FANTASY XI"),
        base.join("PlayOnlineEU")
            .join("SquareEnix")
            .join("FINAL FANTASY XI"),
        base.join("SQUARE")
            .join("PlayOnline")
            .join("FINAL FANTASY XI"),
    ];
    if let Some(parent) = base.parent() {
        candidates.push(parent.join("FINAL FANTASY XI"));
    }
    for prefix_sub in ["drive_c", "pfx/drive_c"] {
        let dc = base.join(prefix_sub);
        if dc.is_dir() {
            for prog in ["Program Files (x86)", "Program Files"] {
                let pf = dc.join(prog);
                candidates.push(pf.join("PlayOnline/SquareEnix/FINAL FANTASY XI"));
                candidates.push(pf.join("PlayOnlineUS/SquareEnix/FINAL FANTASY XI"));
                candidates.push(pf.join("PlayOnlineEU/SquareEnix/FINAL FANTASY XI"));
                candidates.push(pf.join("SQUARE/PlayOnline/FINAL FANTASY XI"));
            }
        }
    }

    let Some(ffxi_dir) = candidates.into_iter().find(|d| dir_has_ffxi_dlls(d)) else {
        return Err(format!(
            "Could not find FINAL FANTASY XI (FFXiMain.dll) under {}",
            selected.display()
        ));
    };

    let base_str = base.to_string_lossy();
    let sibling_pol = ffxi_dir
        .parent()
        .map(|p| p.join("PlayOnlineViewer"))
        .filter(|p| has_polcore_dll(&p.to_string_lossy()));
    let selected_pol = has_polcore_dll(&base_str).then(|| base.to_path_buf());
    let ffxi_str = ffxi_dir.to_string_lossy();

    let mut pol_dir = selected_pol
        .or(sibling_pol)
        .or_else(|| probe_pol_dir(Region::Us, Some(&ffxi_str)).map(PathBuf::from))
        .or_else(|| probe_pol_dir(Region::Eu, Some(&ffxi_str)).map(PathBuf::from))
        .or_else(|| probe_pol_dir(Region::Jp, Some(&ffxi_str)).map(PathBuf::from))
        .unwrap_or_else(|| {
            ffxi_dir
                .parent()
                .unwrap_or(&ffxi_dir)
                .join("PlayOnlineViewer")
        });
    if !pol_dir.exists()
        && let Some(sib) = ffxi_dir.parent().map(|p| p.join("PlayOnlineViewer"))
    {
        pol_dir = sib;
    }

    let pol_str_lower = pol_dir.to_string_lossy().to_ascii_lowercase();
    let ffxi_str_lower = ffxi_str.to_ascii_lowercase();
    let region = if crate::util::join_case_insensitive(
        &pol_dir,
        std::ffi::OsStr::new("polcoreEU.dll"),
    )
    .is_file()
        || pol_str_lower.contains("playonlineeu")
        || ffxi_str_lower.contains("playonlineeu")
    {
        Region::Eu
    } else if ffxi_str_lower.contains("/square/playonline/")
        || ffxi_str_lower.contains("\\square\\playonline\\")
    {
        Region::Jp
    } else {
        Region::Us
    };

    let wine_prefix = if cfg!(target_os = "windows") {
        None
    } else {
        ffxi_dir
            .ancestors()
            .find(|a| {
                a.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case("drive_c"))
            })
            .and_then(std::path::Path::parent)
            .map(|p| p.to_string_lossy().into_owned())
    };

    Ok((ffxi_dir, pol_dir, region, wine_prefix))
}

fn tool_progress(
    tool_name: &'static str,
    active: bool,
    percent: u8,
    step: impl Into<String>,
    detail: impl Into<String>,
) -> ToolInstallProgress {
    ToolInstallProgress {
        tool_name,
        active,
        succeeded: false,
        percent,
        step: step.into(),
        detail: detail.into(),
        installed_dll: None,
        rescan_tools: false,
    }
}

#[cfg(not(target_os = "windows"))]
fn prepare_wire_spec(mut spec: LaunchSpec, inst: &Installation) -> LaunchSpec {
    runner::prepare_spec_for_wine(&mut spec, inst);
    spec
}

#[cfg(target_os = "windows")]
fn prepare_wire_spec(spec: LaunchSpec, _inst: &Installation) -> LaunchSpec {
    spec
}

impl Drop for Engine {
    fn drop(&mut self) {
        if self.pending_layout_save_due.take().is_some() {
            self.save_config();
        }
        self.shutdown_idle_hosts();
        self.logs.flush();
    }
}

fn parse_pad_flags(raw: Option<&str>) -> [bool; 6] {
    let mut flags = [true, false, true, true, true, true];
    let Some(s) = raw else {
        return flags;
    };
    let tokens: Vec<char> = s.chars().filter(|c| *c == '0' || *c == '1').collect();
    for (i, ch) in tokens.into_iter().take(6).enumerate() {
        flags[i] = ch == '1';
    }
    flags
}

fn format_pad_flags(flags: [bool; 6]) -> String {
    flags
        .iter()
        .map(|&b| if b { "1" } else { "0" })
        .collect::<Vec<_>>()
        .join(",")
}

fn next_hook(hook: HookLayer) -> HookLayer {
    match hook {
        HookLayer::Windower4 => HookLayer::Ashita4,
        HookLayer::Ashita4 => HookLayer::Vanilla,
        HookLayer::Vanilla => HookLayer::Windower4,
    }
}

#[derive(Default)]
struct ImportApplySummary {
    added: usize,
    updated: usize,
    groups_added: usize,
    totp_count: usize,
    needs_se_password: bool,
    replaced_starter: bool,
    hotkeys_updated: bool,
    enable_start_with_windows: bool,
}

fn apply_bundle_to_state(
    config: &mut LauncherConfig,
    vault: &mut CredentialVault,
    bundle: ImportBundle,
) -> ImportApplySummary {
    let mut summary = ImportApplySummary::default();
    let source = bundle.source_name;

    let mut install_id_remap: HashMap<String, String> = HashMap::new();
    for inst in bundle.installations {
        let orig_id = inst.id.clone();
        if let Some(existing) = config
            .installations
            .iter_mut()
            .find(|i| i.ffxi_dir.eq_ignore_ascii_case(&inst.ffxi_dir))
        {
            if has_polcore_dll(&inst.pol_dir) || !has_polcore_dll(&existing.pol_dir) {
                existing.pol_dir = inst.pol_dir;
            }
            install_id_remap.insert(orig_id, existing.id.clone());
        } else {
            config.installations.insert(0, inst);
            install_id_remap.insert(orig_id.clone(), orig_id);
        }
    }

    if let Some(w) = bundle.windower_path {
        config.settings.windower_path = Some(w);
    }
    if let Some(a) = bundle.ashita_path {
        config.settings.ashita_path = Some(a);
    }

    let s = bundle.settings;
    if let Some(v) = s.language {
        config.settings.language = v;
    }
    if let Some(v) = s.light_theme {
        config.settings.light_theme = v;
    }
    if let Some(v) = s.privacy_mode {
        config.settings.privacy_mode = v;
    }
    if let Some(v) = s.close_to_tray {
        config.settings.close_to_tray = v;
    }
    if s.start_with_windows == Some(true) {
        summary.enable_start_with_windows = true;
    }
    if let Some(v) = s.controller_navigation {
        config.settings.controller_navigation = v;
    }
    if let Some(v) = s.show_lookbar {
        config.settings.show_lookbar = v;
    }
    if let Some(v) = s.pre_sign_in {
        config.settings.pre_sign_in = v;
    }
    if let Some(v) = s.keep_signed_in {
        config.settings.keep_signed_in = v;
    }
    if let Some(v) = s.close_games_instantly {
        config.settings.close_games_instantly = v;
    }
    if let Some(v) = s.auto_check_updates {
        config.settings.auto_check_updates = v;
    }
    if let Some(v) = s.auto_install_updates {
        config.settings.auto_install_updates = v;
    }
    if let Some(v) = s.reshade_enabled {
        config.settings.reshade_enabled = v;
    }
    if let Some(pref) = s.preferred_wrapper {
        for inst in &mut config.installations {
            if !inst.patch_locked {
                inst.wrapper = pref;
            }
        }
    }
    if let Some(v) = s.ah_server {
        config.settings.ah_server = v;
    }
    if let Some(v) = s.default_windower_profile {
        config.settings.default_windower_profile = Some(v);
    }
    if let Some(v) = s.default_ashita_ini {
        config.settings.default_ashita_ini = Some(v);
    }
    if let Some(v) = s.installer_dir {
        config.settings.installer_dir = Some(v);
    }
    if let Some(list) = s.companion_programs {
        config.settings.launch_companions = list.iter().any(|p| p.enabled);
        config.settings.companion_programs = list;
    }
    if let Some(v) = s.remember_windows {
        config.settings.remember_windows = v;
    }
    if let Some(v) = s.restore_windows_on_launch {
        config.settings.restore_windows_on_launch = v;
    }
    if let Some(v) = s.restore_window_size {
        config.settings.restore_window_size = v;
    }
    if let Some(v) = s.offer_relaunch {
        config.settings.offer_relaunch = v;
    }
    if let Some(v) = s.auto_relaunch_crashes {
        config.settings.auto_relaunch_crashes = v;
    }
    if let Some(v) = s.backup_before_update {
        config.settings.backup_before_update = v;
    }
    if let Some(v) = s.backup_keep_count {
        config.settings.backup_keep_count = v.clamp(1, 50);
    }
    if let Some(v) = s.mute_bg_boxes {
        config.settings.mute_bg_boxes = v;
    }
    if let Some(v) = s.discord_rpc {
        config.settings.discord_rpc = v;
    }
    if let Some(v) = s.record_playtime {
        config.settings.record_playtime = v;
    }

    // If the workspace only contains the 3 default starter accounts, replace them.
    let only_starter = config.accounts.len() == 3
        && config.accounts[0].id == "main"
        && config.accounts[1].id == "alt-1"
        && config.accounts[2].id == "lsb-1";
    if only_starter && !bundle.accounts.is_empty() {
        config.accounts.clear();
        summary.replaced_starter = true;
    }

    let default_install_id = config
        .installations
        .first()
        .map(|i| i.id.clone())
        .unwrap_or_else(|| "retail-us".into());

    let mut account_id_remap: HashMap<String, String> = HashMap::new();
    for mut item in bundle.accounts {
        let imported_id = item.profile.id.clone();
        if let Some(mapped) = install_id_remap.get(&item.profile.install_id) {
            item.profile.install_id = mapped.clone();
        }
        if !config
            .installations
            .iter()
            .any(|i| i.id == item.profile.install_id)
        {
            item.profile.install_id = default_install_id.clone();
        }
        if item.credentials.totp_secret.is_some() {
            summary.totp_count += 1;
        }
        if !item.profile.target.is_private() && item.credentials.se_password.is_empty() {
            summary.needs_se_password = true;
        }

        if let Some(existing) = config.accounts.iter_mut().find(|a| {
            (!item.profile.pol_id.is_empty() && a.pol_id.eq_ignore_ascii_case(&item.profile.pol_id))
                || a.name.eq_ignore_ascii_case(&item.profile.name)
        }) {
            if source != "PlayOnline Viewer" {
                existing.hook = item.profile.hook;
                existing.auto_login_slot = item.profile.auto_login_slot;
                if item.profile.pre_sign_in.is_some() {
                    existing.pre_sign_in = item.profile.pre_sign_in;
                }
                existing.mute_in_background |= item.profile.mute_in_background;
                existing.playtime_secs = existing.playtime_secs.max(item.profile.playtime_secs);
                existing.sessions_count = existing.sessions_count.max(item.profile.sessions_count);
                if existing.last_played.is_none() {
                    existing.last_played = item.profile.last_played;
                }
                if existing.virtual_config.window_pos.is_none() {
                    existing.virtual_config.window_pos = item.profile.virtual_config.window_pos;
                }
                if existing.virtual_config.window_size.is_none() {
                    existing.virtual_config.window_size = item.profile.virtual_config.window_size;
                }
            }
            existing.install_id = item.profile.install_id;
            if !item.profile.pol_id.is_empty() {
                existing.pol_id = item.profile.pol_id;
            }
            if item.profile.windower_profile.is_some() {
                existing.windower_profile = item.profile.windower_profile;
            }
            if item.profile.ashita_ini.is_some() {
                existing.ashita_ini = item.profile.ashita_ini;
            }
            account_id_remap.insert(imported_id, existing.id.clone());
            vault.merge(existing.id.clone(), item.credentials);
            summary.updated += 1;
        } else {
            let id = item.profile.id.clone();
            account_id_remap.insert(imported_id, id.clone());
            config.accounts.push(item.profile);
            vault.set(id, item.credentials);
            summary.added += 1;
        }
    }

    // Apply saved selection groups with remapped account IDs.
    for mut grp in bundle.groups {
        grp.account_ids = grp
            .account_ids
            .into_iter()
            .filter_map(|id| account_id_remap.get(&id).cloned())
            .collect();
        if grp.account_ids.is_empty() {
            continue;
        }
        if !config
            .groups
            .iter()
            .any(|g| g.name.eq_ignore_ascii_case(&grp.name))
        {
            config.groups.push(grp);
            summary.groups_added += 1;
        }
    }

    // Apply migrated keyboard & controller hotkeys with remapped per-account IDs.
    if let Some(mut hk) = s.hotkeys {
        hk.per_account = hk
            .per_account
            .into_iter()
            .filter_map(|(k, v)| account_id_remap.get(&k).cloned().map(|mapped| (mapped, v)))
            .collect();
        hk.pad_per_account = hk
            .pad_per_account
            .into_iter()
            .filter_map(|(k, v)| account_id_remap.get(&k).cloned().map(|mapped| (mapped, v)))
            .collect();
        config.settings.hotkeys = hk;
        summary.hotkeys_updated = true;
    }

    summary
}

#[cfg(any(target_os = "windows", test))]
fn v1_explicitly_disabled_dgvoodoo(v1_dir: Option<&std::path::Path>) -> bool {
    let Some(dir) = v1_dir else {
        return false;
    };
    let Ok(raw) = std::fs::read_to_string(dir.join("settings.json")) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}'))
    else {
        return false;
    };
    val.get("dgvoodoo").and_then(serde_json::Value::as_bool) == Some(false)
}

/// One-time automatic healing for Windows configs written by earlier 1.3.0 test builds:
/// - Pulls untouched 1.2.x `Runtime/dgvoodoo/2.87.6` + `Runtime/reshade` if managed dgVoodoo2 isn't staged yet.
/// - Migrates Windows no-op `DxvkD3d8` installations to `DgVoodoo2` (or `Native` if 1.2.x explicitly had `"dgvoodoo": false`).
/// - Restores `cv1-*` accounts that earlier 1.3.0 forced into `ZeroGpu` back to `EcoMode::Full` (never runs again once saved).
///
/// Returns `(config_changed, should_auto_install_dgvoodoo)`.
#[cfg(any(target_os = "windows", test))]
fn heal_windows_legacy_dxvk_config(
    config: &mut LauncherConfig,
    data_dir: &std::path::Path,
    host_exe: &std::path::Path,
    v1_dir: Option<&std::path::Path>,
    logs: &LogRing,
) -> (bool, bool) {
    let has_dxvk = config
        .installations
        .iter()
        .any(|i| i.wrapper == GraphicsWrapper::DxvkD3d8);
    let has_dgvoodoo = config
        .installations
        .iter()
        .any(|i| i.wrapper == GraphicsWrapper::DgVoodoo2);
    if !has_dxvk && !has_dgvoodoo {
        return (false, false);
    }

    let mut dg_ready = graphics::dgvoodoo_installed(&graphics::dgvoodoo_dir(data_dir));
    if !dg_ready
        && let Some(v1_root) = v1_dir.and_then(crystal_v1_root_dir)
        && graphics::migrate_v1_dgvoodoo_and_reshade(
            &v1_root,
            data_dir,
            host_exe,
            config.settings.reshade_enabled,
        )
    {
        dg_ready = true;
        logs.info(
            "graphics",
            format!(
                "Migrated Crystal Launcher 1.2.x dgVoodoo2/ReShade files from {}",
                v1_root.display()
            ),
        );
    }

    if !has_dxvk {
        return (false, false);
    }

    let target_wrapper = if v1_explicitly_disabled_dgvoodoo(v1_dir) {
        GraphicsWrapper::Native
    } else {
        GraphicsWrapper::DgVoodoo2
    };
    for inst in &mut config.installations {
        if inst.wrapper == GraphicsWrapper::DxvkD3d8 {
            inst.wrapper = target_wrapper;
            logs.info(
                "graphics",
                format!(
                    "Migrated '{}' graphics wrapper from Linux-only DXVK to {}",
                    inst.name,
                    inst.wrapper.label()
                ),
            );
        }
    }

    let mut restored_eco = 0usize;
    for acc in &mut config.accounts {
        if acc.id.starts_with("cv1-") && acc.eco == EcoMode::default_zero_gpu() {
            acc.eco = EcoMode::Full;
            acc.block_unfocused_pad = false;
            restored_eco += 1;
        }
    }
    if restored_eco > 0 {
        logs.info(
            "import",
            format!(
                "Restored {restored_eco} imported account(s) from forced Zero-GPU back to Full performance"
            ),
        );
    }

    let should_auto_install = target_wrapper == GraphicsWrapper::DgVoodoo2 && !dg_ready;
    (true, should_auto_install)
}

#[cfg(test)]
fn seed_starter_workspace(config: &mut LauncherConfig) {
    config.installations = vec![
        Installation {
            id: "retail-us".into(),
            name: "PlayOnline US (Retail)".into(),
            region: Region::Us,
            ffxi_dir: r"C:\Program Files (x86)\PlayOnline\SquareEnix\FINAL FANTASY XI".into(),
            pol_dir: r"C:\Program Files (x86)\PlayOnline\SquareEnix\PlayOnlineViewer".into(),
            patch_locked: false,
            wrapper: GraphicsWrapper::DxvkD3d8,
            wine_prefix: None,
            proton_path: None,
        },
        Installation {
            id: "lsb-private".into(),
            name: "LandSandBoat (Private)".into(),
            region: Region::Us,
            ffxi_dir: r"C:\Games\FFXI-LSB".into(),
            pol_dir: r"C:\Games\FFXI-LSB\PlayOnlineViewer".into(),
            patch_locked: true,
            wrapper: GraphicsWrapper::DxvkD3d8,
            wine_prefix: None,
            proton_path: None,
        },
    ];

    config.accounts = vec![
        AccountProfile {
            id: "main".into(),
            name: "Main".into(),
            pol_id: "ABCD1234".into(),
            install_id: "retail-us".into(),
            target: ServerTarget::Retail { region: Region::Us },
            hook: HookLayer::Windower4,
            eco: EcoMode::Full,
            checked: true,
            auto_login_slot: Some(1),
            pre_sign_in: None,
            prevent_idle_priority: true,
            block_unfocused_pad: false,
            playtime_secs: 0,
            sessions_count: 0,
            last_played: None,
            mute_in_background: false,
            virtual_config: VirtualGameConfig::default(),
            windower_profile: None,
            ashita_ini: None,
            portrait: None,
        },
        AccountProfile {
            id: "alt-1".into(),
            name: "Support Box".into(),
            pol_id: "EFGH5678".into(),
            install_id: "retail-us".into(),
            target: ServerTarget::Retail { region: Region::Us },
            hook: HookLayer::Windower4,
            eco: EcoMode::default_zero_gpu(),
            checked: true,
            auto_login_slot: Some(1),
            pre_sign_in: None,
            prevent_idle_priority: true,
            block_unfocused_pad: true,
            playtime_secs: 0,
            sessions_count: 0,
            last_played: None,
            mute_in_background: false,
            virtual_config: VirtualGameConfig::default(),
            windower_profile: None,
            ashita_ini: None,
            portrait: None,
        },
        AccountProfile {
            id: "lsb-1".into(),
            name: "Private Server".into(),
            pol_id: String::new(),
            install_id: "lsb-private".into(),
            target: ServerTarget::LandSandBoat {
                name: "LandSandBoat".into(),
                host: "127.0.0.1".into(),
                auth_port: 54231,
                data_port: 54230,
                view_port: 54001,
                tls: true,
                hairpin: false,
                fingerprint_sha256: None,
            },
            hook: HookLayer::Ashita4,
            eco: EcoMode::default_ghost(),
            checked: false,
            auto_login_slot: Some(1),
            pre_sign_in: None,
            prevent_idle_priority: true,
            block_unfocused_pad: true,
            playtime_secs: 0,
            sessions_count: 0,
            last_played: None,
            mute_in_background: false,
            virtual_config: VirtualGameConfig::default(),
            windower_profile: None,
            ashita_ini: None,
            portrait: None,
        },
    ];
}

fn rebind_placeholder_retail_accounts(config: &mut LauncherConfig, logs: &LogRing) -> usize {
    let real_retail = config
        .installations
        .iter()
        .find(|i| !i.patch_locked && std::path::Path::new(&i.ffxi_dir).is_dir())
        .map(|i| (i.id.clone(), i.name.clone()));
    let Some((real_id, real_name)) = real_retail else {
        return 0;
    };
    let mut rebound = 0usize;
    for acc in &mut config.accounts {
        if acc.target.is_private() || acc.install_id == real_id {
            continue;
        }
        let cur_exists = config
            .installations
            .iter()
            .find(|i| i.id == acc.install_id)
            .is_some_and(|i| std::path::Path::new(&i.ffxi_dir).is_dir());
        if !cur_exists {
            acc.install_id = real_id.clone();
            logs.info(
                "discovery",
                format!("Linked '{}' to detected installation '{real_name}'", acc.name),
            );
            rebound += 1;
        }
    }
    rebound
}

enum TotpClaim {
    Ready(String),
    WaitNextWindow { wait_secs: u64 },
    Unavailable,
}

fn claim_fresh_totp_inner(
    used: &mut HashMap<(String, String), Instant>,
    se_id: &str,
    secret: &str,
) -> TotpClaim {
    let now_inst = Instant::now();
    used.retain(|_, ts| now_inst.duration_since(*ts) < Duration::from_secs(120));
    let Ok(now_unix) = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
    else {
        return TotpClaim::Unavailable;
    };
    let Some(code) = generate_totp(secret, now_unix) else {
        return TotpClaim::Unavailable;
    };
    let key = (se_id.trim().to_ascii_lowercase(), code.clone());
    if used.contains_key(&key) {
        let wait_secs = (30 - (now_unix % 30)) + 1;
        return TotpClaim::WaitNextWindow { wait_secs };
    }
    used.insert(key, now_inst);
    TotpClaim::Ready(code)
}

fn probe_install_versions(
    installations: &[Installation],
) -> HashMap<String, (Option<String>, Option<String>)> {
    installations
        .iter()
        .map(|inst| (inst.id.clone(), read_install_versions(inst)))
        .collect()
}

fn format_compact_duration(secs: u64) -> String {
    let mins = secs / 60;
    if mins >= 60 {
        format!("{}h {}m", mins / 60, mins % 60)
    } else if mins > 0 {
        format!("{mins}m")
    } else {
        "<1m".into()
    }
}

fn open_folder_in_shell(dir: &std::path::Path) {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer").arg(dir).spawn();
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(mut child) = std::process::Command::new("xdg-open").arg(dir).spawn() {
            let _ = std::thread::Builder::new()
                .name("crystal-xdg-open-reap".into())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
    }
}

fn allow_foreground_handoff() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY};
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_seeded_for_test(dir: PathBuf) -> Engine {
        let _ = std::fs::remove_dir_all(&dir);
        let mut engine = Engine::new(dir.clone(), PathBuf::from("nonexistent-pol.exe"));
        seed_starter_workspace(&mut engine.config);
        engine.save_config();
        engine.refresh_fs_probe_cache();
        engine
    }

    #[test]
    fn external_bootloader_accounts_start_their_loader_not_a_crystal_host() {
        let dir = std::env::temp_dir().join(format!("crystal-bootloader-test-{}", std::process::id()));
        let mut engine = new_seeded_for_test(dir.clone());
        let idx = engine.config.accounts.iter().position(|a| a.id == "lsb-1").unwrap();
        engine.config.accounts[idx].target = ServerTarget::ExternalBootloader {
            name: "TestServer".into(),
            exe_path: "missing-loader-for-test.exe".into(),
            args: vec!["--server".into(), "127.0.0.1".into()],
        };
        engine.dispatch(EngineAction::LaunchOne(idx));
        // The loader is looked for in the install's FFXI folder; a missing one is an error on the
        // row, and no Crystal host is spawned for the account.
        assert!(!engine.supervisor.has_host("lsb-1"));
        let session = engine.sessions.get("lsb-1").unwrap();
        assert_eq!(session.lamp, AccountLamp::Error);
        assert!(session.status_text.contains("missing-loader-for-test.exe"), "{}", session.status_text);
        assert!(!session.external_live && session.external_pid.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fresh_install_starts_empty_and_unreadable_config_is_preserved() {
        let dir = std::env::temp_dir().join(format!("crystal-fresh-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = Engine::new(dir.clone(), PathBuf::from("nonexistent-pol.exe"));
        let snap = engine.snapshot();
        assert!(snap.accounts.is_empty(), "fresh workspace should start empty for onboarding");
        assert!(!snap.can_undo_layout);

        // Corrupt crystal.toml must never be clobbered by subsequent settings actions.
        std::fs::create_dir_all(&dir).unwrap();
        let corrupt = "this = [not valid toml";
        std::fs::write(dir.join("crystal.toml"), corrupt).unwrap();
        let mut broken = Engine::new(dir.clone(), PathBuf::from("nonexistent-pol.exe"));
        assert!(broken.config_load_error.is_some());
        broken.dispatch(EngineAction::ToggleTheme);
        assert_eq!(std::fs::read_to_string(dir.join("crystal.toml")).unwrap(), corrupt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn layout_undo_companions_game_settings_and_dgvoodoo_gating() {
        let dir = std::env::temp_dir().join(format!("crystal-features-test-{}", std::process::id()));
        let mut engine = new_seeded_for_test(dir.clone());

        // 1. Layout preset captures undo and RestorePreviousLayout reverts it.
        engine.dispatch(EngineAction::SetAccountWindowPos {
            idx: 0,
            pos: Some((123, 456)),
        });
        assert!(!engine.snapshot().can_undo_layout);
        engine.dispatch(EngineAction::SetLayoutPreset("main_large".into()));
        assert!(engine.snapshot().can_undo_layout);
        assert_ne!(engine.snapshot().accounts[0].window_pos, Some((123, 456)));
        engine.dispatch(EngineAction::RestorePreviousLayout);
        assert!(!engine.snapshot().can_undo_layout);
        assert_eq!(engine.snapshot().accounts[0].window_pos, Some((123, 456)));

        // 2. Game settings snapshot save & restore preserves resolution and graphics keys.
        engine.dispatch(EngineAction::SetAccountResolution {
            idx: 0,
            width: 2560,
            height: 1440,
        });
        engine.dispatch(EngineAction::SaveGameSettingsBackup(0));
        let backup_id = engine.snapshot().game_settings_backups[0].id.clone();
        engine.dispatch(EngineAction::SetAccountResolution {
            idx: 0,
            width: 800,
            height: 600,
        });
        engine.dispatch(EngineAction::RestoreGameSettingsBackup {
            account_idx: 0,
            backup_id,
        });
        assert_eq!(engine.snapshot().accounts[0].resolution, (2560, 1440));

        // 3. Companion program management.
        let tool = std::env::current_exe().unwrap();
        engine.dispatch(EngineAction::ToggleLaunchCompanions);
        engine.dispatch(EngineAction::AddCompanionProgram(tool.clone()));
        engine.dispatch(EngineAction::SaveCompanionArguments {
            path: tool.clone(),
            arguments: "--minimized".into(),
        });
        assert_eq!(engine.snapshot().settings.companion_programs.len(), 1);
        assert_eq!(
            engine.snapshot().settings.companion_programs[0].arguments,
            "--minimized"
        );
        engine.dispatch(EngineAction::ToggleCompanionProgram(tool.clone()));
        assert!(!engine.snapshot().settings.companion_programs[0].enabled);
        engine.dispatch(EngineAction::RemoveCompanionProgram(tool));
        assert!(engine.snapshot().settings.companion_programs.is_empty());

        // 4. dgVoodoo2 launch gating fails when managed dgVoodoo2 is not installed.
        let inst_id = engine.config.accounts[0].install_id.clone();
        if let Some(inst) = engine
            .config
            .installations
            .iter_mut()
            .find(|i| i.id == inst_id)
        {
            inst.ffxi_dir = dir.join("missing-ffxi").to_string_lossy().into_owned();
            inst.pol_dir = dir.join("missing-pol").to_string_lossy().into_owned();
            inst.wrapper = GraphicsWrapper::DgVoodoo2;
        }
        engine.dispatch(EngineAction::LaunchOne(0));
        assert_eq!(
            engine.snapshot().accounts[0].status_text,
            "Install dgVoodoo2 in Settings -> Graphics"
        );

        // 5. Locked keyring stores session-only credentials without overwriting vault.bin.
        engine.vault.access_error = Some("Keyring locked".into());
        engine.dispatch(EngineAction::SaveAccountCredentials {
            idx: 0,
            creds: {
                let mut c = AccountCredentials::default();
                c.pol_password = "temp".into();
                c
            },
        });
        assert!(engine.vault.is_session_only("main"));
        assert!(!dir.join("vault.bin").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_dispatches_actions_headlessly_without_ui() {
        let dir = std::env::temp_dir().join(format!("crystal-engine-test-{}", std::process::id()));
        let mut engine = new_seeded_for_test(dir.clone());

        let s0 = engine.snapshot();
        assert_eq!(s0.accounts.len(), 3);
        assert_eq!(s0.picked_count, 2);
        assert!(!s0.settings.privacy_mode);

        engine.dispatch(EngineAction::TogglePrivacy);
        let s1 = engine.snapshot();
        assert!(s1.settings.privacy_mode);
        assert_eq!(s1.accounts[0].display_name, "Account 1");

        engine.dispatch(EngineAction::CycleAccountEco(0));
        let s2 = engine.snapshot();
        assert!(matches!(s2.accounts[0].eco, EcoMode::EcoFps { .. }));

        engine.dispatch(EngineAction::SetAccountResolution {
            idx: 0,
            width: 1280,
            height: 800,
        });
        engine.dispatch(EngineAction::ApplyPadPreset {
            idx: 0,
            preset: PadPreset::SteamDeck,
        });
        engine.dispatch(EngineAction::TogglePadModeBit { idx: 0, bit: 1 });
        engine.dispatch(EngineAction::CycleAhServer);
        let s3 = engine.snapshot();
        assert_eq!(s3.accounts[0].resolution, (1280, 800));
        assert!(s3.accounts[0].pad_flags[1]);
        assert_eq!(s3.settings.ah_server, "Bahamut");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn simultaneous_launch_starts_all_picked_with_zero_delay_and_updates_hook_profiles() {
        let dir = std::env::temp_dir().join(format!("crystal-instant-test-{}", std::process::id()));
        let mut engine = new_seeded_for_test(dir.clone());
        // Isolate test from any real FFXI installation on the host machine so LaunchPicked
        // exercises direct zero-delay launch without triggering live POLP auto-updates.
        for inst in &mut engine.config.installations {
            inst.ffxi_dir = dir.join("missing-ffxi").to_string_lossy().into_owned();
            inst.pol_dir = dir.join("missing-pol").to_string_lossy().into_owned();
            engine.install_update_status.insert(
                inst.id.clone(),
                InstallUpdateStatus::UpToDate {
                    ffxi_ver: "30261102_0".into(),
                    pol_ver: "30261102_0".into(),
                },
            );
        }

        engine.dispatch(EngineAction::SetAccountWindowerProfile {
            idx: 0,
            profile: Some("MainBox".into()),
        });
        engine.dispatch(EngineAction::SetAccountAshitaIni {
            idx: 2,
            ini: Some("retailmain.ini".into()),
        });
        let s0 = engine.snapshot();
        assert_eq!(s0.accounts[0].windower_profile.as_deref(), Some("MainBox"));
        assert_eq!(s0.accounts[2].ashita_ini.as_deref(), Some("retailmain.ini"));

        // Starter workspace has 2 checked accounts: both attempt launch immediately (0 ms delay).
        engine.dispatch(EngineAction::LaunchPicked);
        let s1 = engine.snapshot();
        assert_eq!(s1.accounts[0].lamp, AccountLamp::Error);
        assert_eq!(s1.accounts[1].lamp, AccountLamp::Error);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn outdated_retail_install_gates_play_into_autoupdate() {
        let dir = std::env::temp_dir().join(format!("crystal-gate-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fake_ffxi = dir.join("ffxi");
        let fake_pol = dir.join("pol");
        let mut engine = new_seeded_for_test(dir.clone());
        std::fs::create_dir_all(&fake_ffxi).unwrap();
        std::fs::create_dir_all(&fake_pol).unwrap();
        engine.config.settings.backup_before_update = false;
        let inst_id = engine.config.accounts[0].install_id.clone();
        engine.config.accounts[1].install_id = inst_id.clone();
        if let Some(inst) = engine
            .config
            .installations
            .iter_mut()
            .find(|i| i.id == inst_id)
        {
            inst.ffxi_dir = fake_ffxi.to_string_lossy().into_owned();
            inst.pol_dir = fake_pol.to_string_lossy().into_owned();
            inst.patch_locked = false;
        }
        engine.refresh_fs_probe_cache();
        engine.install_update_status.insert(
            inst_id.clone(),
            InstallUpdateStatus::UpdateAvailable {
                pol_local: Some("30250101_0".into()),
                pol_server: "30261102_0".into(),
                pol_needs_update: true,
                ffxi_local: Some("30250101_0".into()),
                ffxi_server: "30261102_0".into(),
                ffxi_needs_update: true,
            },
        );

        assert!(engine.picked_retail_needs_update());
        engine.dispatch(EngineAction::LaunchPicked);
        let s1 = engine.snapshot();
        assert_eq!(s1.accounts[0].lamp, AccountLamp::Working);
        assert_eq!(s1.accounts[0].status_text, "Updating…");
        assert_eq!(s1.accounts[1].lamp, AccountLamp::Working);
        assert_eq!(s1.accounts[1].status_text, "Updating…");
        assert_eq!(
            engine.pending_launch_after_update.get(&inst_id).map(Vec::as_slice),
            Some(&[0usize, 1usize][..])
        );

        engine.dispatch(EngineAction::CancelUpdateJob);
        let s2 = engine.snapshot();
        assert_eq!(s2.accounts[0].lamp, AccountLamp::Ready);
        assert_eq!(s2.accounts[1].lamp, AccountLamp::Ready);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn smart_vault_merge_preserves_existing_secrets_and_layout_actions_persist() {
        let dir = std::env::temp_dir().join(format!("crystal-vault-merge-test-{}", std::process::id()));
        let mut engine = new_seeded_for_test(dir.clone());

        // 1. Seed full credentials including POL password and SE password
        engine.dispatch(EngineAction::SaveAccountCredentials {
            idx: 0,
            creds: AccountCredentials {
                pol_password: "pol-secret-1".into(),
                se_id: "hero_se".into(),
                se_password: "se-secret-1".into(),
                totp_secret: Some("JBSWY3DPEHPK3PXP".into()),
                lsb_username: String::new(),
                lsb_password: String::new(),
            },
        });

        // 2. Re-save with only a new TOTP secret (blank password fields): existing secrets must survive.
        engine.dispatch(EngineAction::SaveAccountCredentials {
            idx: 0,
            creds: AccountCredentials {
                pol_password: String::new(),
                se_id: String::new(),
                se_password: String::new(),
                totp_secret: Some("KRUGS4ZANFZSAYJA".into()),
                lsb_username: String::new(),
                lsb_password: String::new(),
            },
        });

        let saved = engine.vault.get("main").expect("vault entry should exist");
        assert_eq!(saved.pol_password, "pol-secret-1");
        assert_eq!(saved.se_id, "hero_se");
        assert_eq!(saved.se_password, "se-secret-1");
        assert_eq!(saved.totp_secret.as_deref(), Some("KRUGS4ZANFZSAYJA"));

        // 3. Verify Window Placement + Global Hotkeys toggle + Starter Retail account uniqueness
        engine.dispatch(EngineAction::SetAccountWindowPos {
            idx: 0,
            pos: Some((1920, 0)),
        });
        engine.dispatch(EngineAction::ToggleGlobalHotkeys);
        engine.dispatch(EngineAction::AddStarterRetailAccount);
        engine.dispatch(EngineAction::AddStarterRetailAccount);

        let snap = engine.snapshot();
        assert_eq!(snap.accounts[0].window_pos, Some((1920, 0)));
        assert!(!snap.settings.global_hotkeys);
        assert_eq!(snap.accounts.len(), 5);
        assert_ne!(snap.accounts[3].id, snap.accounts[4].id);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saved_groups_selection_filters_and_range_pick_work_cleanly() {
        let dir = std::env::temp_dir().join(format!("crystal-groups-test-{}", std::process::id()));
        let mut engine = new_seeded_for_test(dir.clone());

        engine.dispatch(EngineAction::SelectAccountsFilter(AccountSelectionFilter::None));
        assert_eq!(engine.snapshot().picked_count, 0);

        engine.dispatch(EngineAction::SelectAccountRange { from: 0, to: 1 });
        assert_eq!(engine.snapshot().picked_count, 2);

        engine.dispatch(EngineAction::SaveAccountGroup("Main Duo".into()));
        let s1 = engine.snapshot();
        assert_eq!(s1.groups.len(), 1);
        let grp_id = s1.groups[0].id.clone();

        engine.dispatch(EngineAction::RenameAccountGroup {
            group_id: grp_id.clone(),
            new_name: "Static Duo".into(),
        });
        assert_eq!(engine.snapshot().groups[0].name, "Static Duo");

        engine.dispatch(EngineAction::SelectAccountsFilter(AccountSelectionFilter::Invert));
        assert_eq!(engine.snapshot().picked_count, 1);

        engine.dispatch(EngineAction::ApplyAccountGroup(grp_id.clone()));
        assert_eq!(engine.snapshot().picked_count, 2);

        engine.dispatch(EngineAction::DeleteAccountGroup(grp_id));
        assert!(engine.snapshot().groups.is_empty());

        // Custom keyboard + controller hotkeys + canvas window rect & 1 px nudging
        engine.dispatch(EngineAction::SetKeyBinding {
            action: HotkeyAction::FocusAccount("main".into()),
            binding: Some(KeyBinding::new(crate::MOD_MASK_CTRL | crate::MOD_MASK_ALT, b'8' as u32)),
        });
        engine.dispatch(EngineAction::SetPadBinding {
            action: HotkeyAction::CycleNext,
            binding: Some(PadBinding::new(crate::gamepad::PAD_GUIDE)),
        });
        let orig_res = engine.snapshot().accounts[0].resolution;
        engine.dispatch(EngineAction::SetAccountWindowRect {
            idx: 0,
            x: 100,
            y: 200,
            width: 1600,
            height: 900,
            resize_live: true,
        });
        engine.dispatch(EngineAction::NudgeAccountWindow {
            idx: 0,
            dx: 1,
            dy: -1,
        });
        let s2 = engine.snapshot();
        assert_eq!(
            s2.settings
                .hotkeys
                .key_for(&HotkeyAction::FocusAccount("main".into()))
                .map(|b| b.label.as_str()),
            Some("Ctrl+Alt+8")
        );
        assert_eq!(
            s2.settings
                .hotkeys
                .pad_for(&HotkeyAction::CycleNext)
                .map(|b| b.label.as_str()),
            Some("Guide")
        );
        assert_eq!(s2.accounts[0].window_pos, Some((101, 199)));
        assert_eq!(s2.accounts[0].window_size, Some((1600, 900)));
        // Canvas drag/resize must not overwrite Settings Graphics resolution (0001/0002).
        assert_eq!(s2.accounts[0].resolution, orig_res);

        // Clicking a preset immediately updates canvas positions & Reset clears them all
        engine.dispatch(EngineAction::SetLayoutPreset("main_large".into()));
        let s3 = engine.snapshot();
        assert!(s3.accounts[0].window_pos.is_some());
        assert!(s3.accounts[0].window_size.is_some());

        engine.dispatch(EngineAction::ResetAllWindowLayouts);
        let s4 = engine.snapshot();
        assert!(s4.accounts.iter().all(|a| a.window_pos.is_none() && a.window_size.is_none()));

        // Nudging an account whose window_pos is None seeds from its effective preset rect.
        let expected_preview = compute_multi_monitor_layout_rects(
            s4.settings.layout_preset.as_str(),
            s4.accounts.len(),
            &s4.monitors,
            s4.settings.layout_monitor,
        );
        if let Some(&(px, py, _, _)) = expected_preview.get(1) {
            engine.dispatch(EngineAction::NudgeAccountWindow {
                idx: 1,
                dx: 10,
                dy: 5,
            });
            let s5 = engine.snapshot();
            assert_eq!(s5.accounts[1].window_pos, Some((px + 10, py + 5)));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn social_actions_respect_validation_privacy_and_persistence() {
        let dir = std::env::temp_dir().join(format!("crystal-engine-social-{}", std::process::id()));
        let mut engine = new_seeded_for_test(dir.clone());

        // Starts SignedOut with no unread badges.
        let s0 = engine.snapshot();
        assert_eq!(s0.social.state, PolSocialState::SignedOut);
        assert_eq!(s0.social.unread_count, 0);

        // Private server account is rejected.
        engine.dispatch(EngineAction::SocialSignIn {
            account_id: "lsb-1".into(),
            otp: None,
        });
        assert!(matches!(engine.snapshot().social.state, PolSocialState::Error { .. }));

        // Retail account without vaulted credentials returns actionable error
        engine.dispatch(EngineAction::SocialSignIn {
            account_id: "main".into(),
            otp: None,
        });
        assert!(matches!(engine.snapshot().social.state, PolSocialState::Error { .. }));

        // Presence, auto-away, friends, mail, blocking, and privacy masking.
        engine.dispatch(EngineAction::SocialSetPresence(PresenceMode::Away));
        engine.dispatch(EngineAction::SocialToggleApplyGroups);
        engine.dispatch(EngineAction::SocialCycleAutoAway);
        engine.dispatch(EngineAction::SocialAddFriend("Alyria".into()));
        engine.dispatch(EngineAction::SocialSendMessage {
            peer_handle: "Alyria".into(),
            subject: "Dynamis".into(),
            body: "Meet in Jeuno!".into(),
        });

        let s1 = engine.snapshot();
        assert_eq!(s1.social.presence, PresenceMode::Away);
        assert!(s1.social.apply_to_groups);
        assert_eq!(s1.social.auto_away_mins, 15);
        assert_eq!(s1.social.friends.len(), 1);
        assert_eq!(s1.social.messages.len(), 1);

        // Privacy mode masks friend handles and message bodies
        engine.dispatch(EngineAction::TogglePrivacy);
        let s_priv = engine.snapshot();
        assert_eq!(s_priv.social.friends[0].handle, "Friend 1");
        assert!(s_priv.social.messages[0].body.contains("privacy mode"));

        engine.dispatch(EngineAction::SocialBlockFriend("alyria".into()));
        assert_eq!(engine.snapshot().social.blocked.len(), 1);
        engine.dispatch(EngineAction::SocialUnblock("alyria".into()));
        assert!(engine.snapshot().social.blocked.is_empty());

        // Portrait emblem, FFXIAH 16-world server picker, menu resolution, and graphics defaults reset
        engine.dispatch(EngineAction::TogglePrivacy); // back off
        engine.dispatch(EngineAction::SetAccountPortrait {
            idx: 0,
            portrait: Some("RDM".into()),
        });
        engine.dispatch(EngineAction::SetAhServer("Bahamut".into()));
        engine.dispatch(EngineAction::SetAccountMenuResolution {
            idx: 0,
            size: Some((1280, 720)),
        });
        let s2 = engine.snapshot();
        assert_eq!(s2.accounts[0].portrait.as_deref(), Some("RDM"));
        assert_eq!(s2.settings.ah_server, "Bahamut");
        assert_eq!(ffxiah_server_id(&s2.settings.ah_server), 1);
        assert_eq!(s2.accounts[0].virtual_dwords.get("0037"), Some(&1280));
        assert_eq!(s2.accounts[0].virtual_dwords.get("0038"), Some(&720));

        engine.dispatch(EngineAction::ResetAccountGraphicsDefaults(0));
        let s3 = engine.snapshot();
        assert_eq!(s3.accounts[0].resolution, (1920, 1080));
        assert_eq!(s3.accounts[0].window_mode, 3);
        assert_eq!(s3.accounts[0].virtual_dwords.get("0000"), Some(&6));
        assert_eq!(s3.accounts[0].virtual_dwords.get("0044"), Some(&1));
        assert_eq!(s3.accounts[0].virtual_dwords.get("0037"), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn installer_region_and_platform_display_sync_work_cleanly() {
        let dir = std::env::temp_dir().join(format!("crystal-engine-inst-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut engine = Engine::new(dir.clone(), PathBuf::from("nonexistent-pol.exe"));

        engine.dispatch(EngineAction::SetInstallerRegion(Region::Eu));
        let s1 = engine.snapshot();
        assert_eq!(s1.installer_region, Region::Eu);
        assert!(
            s1.installer_status
                .installer_dir
                .to_string_lossy()
                .ends_with("eu")
        );

        engine.dispatch(EngineAction::SetInstallerRegion(Region::Jp));
        assert_eq!(engine.snapshot().installer_region, Region::Jp);

        // Platform display sync adopts a larger multi-monitor topology.
        let simulated = vec![
            MonitorInfo {
                index: 0,
                output_name: Some("DP-1".into()),
                label: "Display 1 (DP-1 · Primary)".into(),
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
                scale_percent: 100,
                primary: true,
            },
            MonitorInfo {
                index: 1,
                output_name: Some("HDMI-A-1".into()),
                label: "Display 2 (HDMI-A-1)".into(),
                x: 2560,
                y: 0,
                width: 1920,
                height: 1080,
                scale_percent: 100,
                primary: false,
            },
            MonitorInfo {
                index: 2,
                output_name: Some("DP-2".into()),
                label: "Display 3 (DP-2)".into(),
                x: 4480,
                y: 0,
                width: 1920,
                height: 1080,
                scale_percent: 100,
                primary: false,
            },
        ];
        engine.dispatch(EngineAction::SyncPlatformDisplays(simulated.clone()));
        assert!(engine.snapshot().monitors.len() >= 3);

        engine.dispatch(EngineAction::RefreshMonitors);
        assert!(!engine.snapshot().monitors.is_empty());

        // TOTP anti-reuse guard claims once per 30s window per SE ID and defers duplicates
        let mut used = HashMap::new();
        let first = claim_fresh_totp_inner(&mut used, "HeroSE", "JBSWY3DPEHPK3PXP");
        assert!(matches!(first, TotpClaim::Ready(_)));
        let second = claim_fresh_totp_inner(&mut used, "herose", "JBSWY3DPEHPK3PXP");
        assert!(matches!(second, TotpClaim::WaitNextWindow { wait_secs } if (1..=31).contains(&wait_secs)));
        // Different SE ID is unaffected
        let other = claim_fresh_totp_inner(&mut used, "AltSE", "JBSWY3DPEHPK3PXP");
        assert!(matches!(other, TotpClaim::Ready(_)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fast_launch_toggles_persist_and_signed_in_state_keeps_play_enabled() {
        let dir = std::env::temp_dir().join(format!("crystal-fastlaunch-test-{}", std::process::id()));
        let mut engine = new_seeded_for_test(dir.clone());

        let s0 = engine.snapshot();
        assert!(s0.settings.warm_standby);
        assert!(!s0.settings.pre_sign_in);
        assert!(!s0.settings.keep_signed_in);
        assert_eq!(s0.signed_in_count, 0);

        engine.dispatch(EngineAction::ToggleWarmStandby);
        engine.dispatch(EngineAction::TogglePreSignIn);
        engine.dispatch(EngineAction::ToggleKeepSignedIn);

        let s1 = engine.snapshot();
        assert!(!s1.settings.warm_standby);
        assert!(s1.settings.pre_sign_in);
        assert!(s1.settings.keep_signed_in);

        // Reload from disk to verify crystal.toml persistence
        let mut reloaded = Engine::new(dir.clone(), PathBuf::from("nonexistent-pol.exe"));
        let sr = reloaded.snapshot();
        assert!(!sr.settings.warm_standby);
        assert!(sr.settings.pre_sign_in);
        assert!(sr.settings.keep_signed_in);

        // Background pre-sign-in counts in signing_in_count, NOT running_count; Play stays enabled
        {
            let sess = reloaded.sessions.entry("main".into()).or_default();
            sess.pre_signing_in = true;
            sess.lamp = AccountLamp::Working;
            sess.status_text = "Signing in".into();
        }
        let s_signing = reloaded.snapshot();
        assert_eq!(s_signing.signing_in_count, 1);
        assert_eq!(s_signing.running_count, 0);
        assert!(!s_signing.all_picked_running);
        assert!(s_signing.accounts[0].pre_signing_in);

        // Simulate a signed-in account: counts in signed_in_count, NOT running_count, Play stays enabled
        {
            let sess = reloaded.sessions.entry("main".into()).or_default();
            sess.pre_signing_in = false;
            sess.signed_in = true;
            sess.lamp = AccountLamp::SignedIn;
            sess.status_text = "Signed in".into();
        }
        let s_signed = reloaded.snapshot();
        assert_eq!(s_signed.signed_in_count, 1);
        assert_eq!(s_signed.running_count, 0);
        assert!(!s_signed.all_picked_running);
        assert_eq!(s_signed.accounts[0].lamp, AccountLamp::SignedIn);

        // SignOutAllSignedIn clears signed-in state.
        reloaded.dispatch(EngineAction::SignOutAllSignedIn);
        let s_out = reloaded.snapshot();
        assert_eq!(s_out.signed_in_count, 0);
        assert_eq!(s_out.accounts[0].lamp, AccountLamp::Ready);

        // Per-account pre-sign-in override protects shared accounts when global is ON,
        // and supports per-account opt-in when global is OFF.
        reloaded.dispatch(EngineAction::SetAccountPreSignIn {
            idx: 1,
            mode: Some(false),
        });
        let s_shared = reloaded.snapshot();
        assert!(s_shared.accounts[0].effective_pre_sign_in);
        assert!(!s_shared.accounts[1].effective_pre_sign_in);

        reloaded.dispatch(EngineAction::TogglePreSignIn); // global OFF
        reloaded.dispatch(EngineAction::SetAccountPreSignIn {
            idx: 0,
            mode: Some(true),
        });
        let s_optin = reloaded.snapshot();
        assert!(!s_optin.settings.pre_sign_in);
        assert!(s_optin.accounts[0].effective_pre_sign_in);
        assert!(!s_optin.accounts[1].effective_pre_sign_in);
        assert!(reloaded.has_any_auto_presign_for_install(&s_optin.accounts[0].install_id));

        // Verify persistence across reload.
        let reloaded2 = Engine::new(dir.clone(), PathBuf::from("nonexistent-pol.exe"));
        let sr2 = reloaded2.snapshot();
        assert_eq!(sr2.accounts[0].pre_sign_in, Some(true));
        assert_eq!(sr2.accounts[1].pre_sign_in, Some(false));
        assert!(sr2.accounts[0].effective_pre_sign_in);
        assert!(!sr2.accounts[1].effective_pre_sign_in);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rail_filters_crash_countdown_cancel_and_discord_status_work() {
        let dir = std::env::temp_dir().join(format!(
            "crystal-sprint1-test-{}",
            rand::random::<u64>()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut engine = Engine::new(dir.clone(), PathBuf::from("nonexistent-pol.exe"));
        engine.dispatch(EngineAction::AddStarterRetailAccount);
        engine.dispatch(EngineAction::AddStarterRetailAccount);
        engine.dispatch(EngineAction::AddStarterPrivateAccount);
        let ids: Vec<String> = engine
            .config
            .accounts
            .iter()
            .map(|a| a.id.clone())
            .collect();

        // Mark account 0 SignedIn, account 1 InGame, account 2 Ready
        {
            let s0 = engine.sessions.entry(ids[0].clone()).or_default();
            s0.signed_in = true;
            s0.lamp = AccountLamp::SignedIn;
            let s1 = engine.sessions.entry(ids[1].clone()).or_default();
            s1.lamp = AccountLamp::Game;
        }

        engine.dispatch(EngineAction::SelectAccountsFilter(
            AccountSelectionFilter::SignedIn,
        ));
        let snap = engine.snapshot();
        assert!(snap.accounts[0].checked);
        assert!(!snap.accounts[1].checked);
        assert!(!snap.accounts[2].checked);

        // Ctrl+click additive InGame adds account 1 without clearing account 0
        engine.dispatch(EngineAction::SelectAccountsFilterAdd(
            AccountSelectionFilter::InGame,
        ));
        let snap = engine.snapshot();
        assert!(snap.accounts[0].checked);
        assert!(snap.accounts[1].checked);
        assert!(!snap.accounts[2].checked);
        assert_eq!(snap.picked_running_count, 1);

        // NotSignedIn excludes both signed-in and live in-game accounts
        engine.dispatch(EngineAction::SelectAccountsFilter(
            AccountSelectionFilter::NotSignedIn,
        ));
        let snap = engine.snapshot();
        assert!(!snap.accounts[0].checked);
        assert!(!snap.accounts[1].checked);
        assert!(snap.accounts[2].checked);

        // Scheduled crash countdown surfaces seconds remaining and Cancel clears schedule while keeping crash entry
        engine.pending_crash_relaunches.insert(
            ids[0].clone(),
            Instant::now() + Duration::from_secs(5),
        );
        engine.crashed.push(CrashedAccountView {
            account_id: ids[0].clone(),
            display_name: "Main".into(),
            reason: "Exited (1)".into(),
            relaunch_in_secs: Some(5),
        });
        let s_crash = engine.snapshot();
        assert!(s_crash.crashed[0].relaunch_in_secs.is_some());

        engine.dispatch(EngineAction::CancelScheduledRelaunch(ids[0].clone()));
        let s_canceled = engine.snapshot();
        assert_eq!(s_canceled.crashed.len(), 1);
        assert_eq!(s_canceled.crashed[0].relaunch_in_secs, None);

        // Discord RPC status toggles between Disabled and Waiting.
        assert_eq!(s_canceled.discord_status, DiscordStatus::Disabled);
        engine.dispatch(EngineAction::ToggleDiscordRpc);
        assert_eq!(engine.snapshot().discord_status, DiscordStatus::Waiting);
        engine.dispatch(EngineAction::ToggleDiscordRpc);
        assert_eq!(engine.snapshot().discord_status, DiscordStatus::Disabled);

        // Paint-drag checked range sets and clears contiguous ranges without skipping rows
        engine.dispatch(EngineAction::SetAccountCheckedRange {
            from: 0,
            to: 2,
            checked: true,
        });
        assert!(engine.snapshot().accounts.iter().all(|a| a.checked));
        engine.dispatch(EngineAction::SetAccountCheckedRange {
            from: 2,
            to: 1,
            checked: false,
        });
        let s_paint = engine.snapshot();
        assert!(s_paint.accounts[0].checked);
        assert!(!s_paint.accounts[1].checked);
        assert!(!s_paint.accounts[2].checked);

        // One-click controller window-swap preset persists & activates pad watcher
        engine.dispatch(EngineAction::SetPadSwapBindings {
            next: Some(PadBinding::new(
                crate::gamepad::PAD_LB | crate::gamepad::PAD_DPAD_RIGHT,
            )),
            prev: Some(PadBinding::new(
                crate::gamepad::PAD_LB | crate::gamepad::PAD_DPAD_LEFT,
            )),
        });
        assert!(engine.has_active_pad_hotkeys());

        // Foreground-aware CycleNext steps from whichever box is actually focused
        for id in &ids {
            let s = engine.sessions.entry(id.clone()).or_default();
            s.lamp = AccountLamp::Game;
            s.telemetry.focused = false;
        }
        engine.sessions.get_mut(&ids[1]).unwrap().telemetry.focused = true;
        engine.last_focused_running = 0; // stale tracker
        engine.handle_hotkey(FiredHotkey {
            event: HotkeyEvent::CycleNext,
            pad_mask: crate::gamepad::PAD_LB | crate::gamepad::PAD_DPAD_RIGHT,
        });
        assert_eq!(engine.last_focused_running, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "hits live public endpoints (FFXIAH, GitHub, Square Enix POLP) and local desktop keyring"]
    fn live_qa_smoke_market_dgvoodoo_release_polp_and_vault() {
        // 1. Live FFXIAH direct match, partial search, and numeric ID across two servers
        let alex = market::fetch_quote("Alexandrite", 28, false).expect("live FFXIAH Alexandrite");
        eprintln!("[LIVE FFXIAH] Direct: {alex:?}");
        assert_eq!(alex.item_id, Some(2488));
        assert!(alex.price.is_some(), "expected live Asura price for Alexandrite");
        assert!(alex.stock.is_some(), "expected live Asura stock for Alexandrite");

        let byne = market::fetch_quote("Byne", 28, false).expect("live FFXIAH Byne search");
        eprintln!("[LIVE FFXIAH] Search: {byne:?}");
        assert!(byne.item.contains("Byne"), "unexpected search hit: {}", byne.item);
        assert!(byne.price.is_some(), "expected live Asura price for Byne");

        let bahamut = market::fetch_quote("2488", 1, false).expect("live FFXIAH Bahamut ID");
        eprintln!("[LIVE FFXIAH] Bahamut ID: {bahamut:?}");
        assert!(bahamut.price.is_some(), "expected live Bahamut price");

        // 2. Live signed release feed check (Ed25519 verification path)
        let rel = release::check_for_update().expect("live GitHub v2-channel check");
        eprintln!("[LIVE RELEASE] {rel:?}");

        // 3. Live dgVoodoo2 download + SHA-256 + extraction + pol.exe sync
        let qa_dir = std::env::temp_dir().join(format!("crystal-live-qa-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&qa_dir);
        std::fs::create_dir_all(&qa_dir).unwrap();
        let fake_host = qa_dir.join("source-pol.exe");
        std::fs::write(&fake_host, b"MZ-QA-HOST").unwrap();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let dg_dir = graphics::install_dgvoodoo(&qa_dir, &fake_host, &cancel)
            .expect("live dgVoodoo2 2.87.6 download + SHA-256 + extract");
        assert!(dg_dir.join("D3D8.dll").is_file());
        assert!(!dg_dir.join("D3DImm.dll").exists());
        assert!(dg_dir.join("dgVoodoo.conf").is_file());
        assert!(dg_dir.join("dgVoodooCpl.exe").is_file());
        let synced = graphics::sync_wrapper_host(&dg_dir, &fake_host).expect("sync host");
        assert_eq!(std::fs::read(&synced).unwrap(), b"MZ-QA-HOST");
        eprintln!("[LIVE DGVOODOO2] Verified & staged cleanly at {}", dg_dir.display());

        // 4. Live read-only retail POLP version check if local retail FFXI exists
        let home_dir = std::env::var("HOME").unwrap_or_default();
        let live_ffxi = PathBuf::from(&home_dir).join(
            "Games/ffxi-retail-us/drive_c/Program Files (x86)/PlayOnline/SquareEnix/FINAL FANTASY XI",
        );
        let live_pol = PathBuf::from(&home_dir).join(
            "Games/ffxi-retail-us/drive_c/Program Files (x86)/PlayOnline/SquareEnix/PlayOnlineViewer",
        );
        if live_ffxi.is_dir() && live_pol.is_dir() {
            let inst = Installation {
                id: "qa-live-retail".into(),
                name: "QA Retail".into(),
                region: Region::Us,
                ffxi_dir: live_ffxi.to_string_lossy().into_owned(),
                pol_dir: live_pol.to_string_lossy().into_owned(),
                patch_locked: false,
                wrapper: GraphicsWrapper::DxvkD3d8,
                wine_prefix: None,
                proton_path: None,
            };
            let status = check_retail_updates(&inst).expect("live SE POLP check");
            eprintln!("[LIVE SE POLP] {status:?}");
        }

        // 5. Live encrypted OS vault roundtrip (dummy credentials only, isolated dir)
        let vault_dir = qa_dir.join("vault-live");
        std::fs::create_dir_all(&vault_dir).unwrap();
        let mut vault = CredentialVault::default();
        vault.set(
            "qa-dummy",
            AccountCredentials {
                pol_password: "dummy-pol-value".into(),
                se_id: "dummy_se".into(),
                se_password: "dummy-se-value".into(),
                totp_secret: Some("JBSWY3DPEHPK3PXP".into()),
                lsb_username: String::new(),
                lsb_password: String::new(),
            },
        );
        vault.save(&vault_dir).expect("live OS vault save");
        let reloaded = CredentialVault::load_or_default(&vault_dir).expect("live OS vault load");
        assert_eq!(
            reloaded.get("qa-dummy").map(|c| c.se_id.as_str()),
            Some("dummy_se")
        );
        let raw_file = std::fs::read(vault_dir.join("vault.bin")).unwrap();
        assert!(
            !raw_file.windows(15).any(|w| w == b"dummy-pol-value"),
            "vault.bin on disk must never contain plaintext"
        );
        eprintln!("[LIVE VAULT] Encrypted roundtrip verified ({} bytes on disk)", raw_file.len());
        #[cfg(target_os = "linux")]
        if let Some(id_bytes) = raw_file.strip_prefix(b"CRV2KEY1")
            && let Ok(arr) = <[u8; 16]>::try_from(id_bytes)
        {
            let id = u128::from_be_bytes(arr);
            let _ = std::process::Command::new("secret-tool")
                .args(["clear", "application", "crystal-launcher", "vault", &format!("{id:032x}")])
                .status();
        }

        let _ = std::fs::remove_dir_all(&qa_dir);
    }

    #[test]
    fn account_pad_remapping_swaps_unbinds_resets_and_persists() {
        let dir = std::env::temp_dir().join(format!("crystal-pad-remap-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let mut engine = new_seeded_for_test(dir.clone());
            // Default US/EU Confirm (slot 7) = A/× (3), Cancel (slot 5) = B/○ (0).
            let s0 = engine.snapshot();
            assert_eq!(s0.accounts[0].padsin, crate::gamepad::FFXI_XINPUT_DEFAULT_PADSIN);
            assert_eq!(s0.accounts[0].padsin[7], 3);
            assert_eq!(s0.accounts[0].padsin[5], 0);

            // Click-to-map Confirm (slot 7) to B/○ (0) -> auto-swaps Cancel (slot 5) to A/× (3).
            engine.dispatch(EngineAction::SetAccountPadButton {
                idx: 0,
                slot: 7,
                code: 0,
            });
            let s1 = engine.snapshot();
            assert_eq!(s1.accounts[0].padsin[7], 0);
            assert_eq!(s1.accounts[0].padsin[5], 3);

            // Bind Jump (slot 30, previously -1) to R1/RB (11) -> Screenshot (slot 25) gets previous (-1).
            engine.dispatch(EngineAction::SetAccountPadButton {
                idx: 0,
                slot: 30,
                code: 11,
            });
            let s2 = engine.snapshot();
            assert_eq!(s2.accounts[0].padsin[30], 11);
            assert_eq!(s2.accounts[0].padsin[25], -1);

            // Attempting to remap a stick axis slot (13) must be ignored to protect stick axes.
            engine.dispatch(EngineAction::SetAccountPadButton {
                idx: 0,
                slot: 13,
                code: 2,
            });
            assert_eq!(engine.snapshot().accounts[0].padsin[13], -33);

            // Unbind Jump (slot 30).
            engine.dispatch(EngineAction::SetAccountPadButton {
                idx: 0,
                slot: 30,
                code: -1,
            });
            assert_eq!(engine.snapshot().accounts[0].padsin[30], -1);

            // Swap Confirm/Cancel restores Confirm=3, Cancel=0.
            engine.dispatch(EngineAction::SwapAccountPadConfirmCancel(0));
            let s3 = engine.snapshot();
            assert_eq!(s3.accounts[0].padsin[7], 3);
            assert_eq!(s3.accounts[0].padsin[5], 0);

            // Bind Map (slot 31) to View/Create (15) and verify persistence across reload.
            engine.dispatch(EngineAction::SetAccountPadButton {
                idx: 0,
                slot: 31,
                code: 15,
            });
            assert_eq!(engine.snapshot().accounts[0].padsin[31], 15);
            assert_eq!(engine.snapshot().accounts[0].padsin[9], -1);
        }

        // Reload engine from disk and verify custom padsin persisted.
        let mut reloaded = Engine::new(dir.clone(), PathBuf::from("pol.exe"));
        let sr = reloaded.snapshot();
        assert_eq!(sr.accounts[0].padsin[31], 15);
        assert_eq!(sr.accounts[0].padsin[9], -1);

        // Reset restores official XInput defaults.
        reloaded.dispatch(EngineAction::ResetAccountPadBindings(0));
        assert_eq!(
            reloaded.snapshot().accounts[0].padsin,
            crate::gamepad::FFXI_XINPUT_DEFAULT_PADSIN
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_boot_automatically_migrates_v1_2_9_settings_once_and_preserves_subsequent_edits() {
        let dir = std::env::temp_dir().join(format!(
            "crystal-auto-migrate-v1-{}",
            rand::random::<u64>()
        ));
        let v1_data = dir.join("Data");
        std::fs::create_dir_all(&v1_data).unwrap();
        std::fs::write(
            v1_data.join("settings.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "light_theme": true,
                "privacy": true,
                "auto_sign_in": true,
                "sign_in_after_game": true,
                "close_games_instantly": true,
                "item_search": false,
                "ah_server": "Odin",
                "windower_profile": "dyna_prof",
                "open_with_game": [{ "path": "/usr/bin/true", "args": "--flag", "enabled": true }]
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            v1_data.join("features.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "no_default_hotkeys": true,
                "hotkeys": { "cycle": "Ctrl+Alt+F9", "pad_cycle": "LT+RB" },
                "recovery": { "offer": true, "auto_relaunch": true },
                "backups": { "keep": 18, "before_update": false },
                "perf": { "mute_background": true },
                "playtime": { "discord": true, "record": false }
            }))
            .unwrap(),
        )
        .unwrap();

        // First boot: no `crystal.toml` exists yet -> automatically imports v1.2.9 Data\
        {
            let mut engine = Engine::new(dir.clone(), PathBuf::from("nonexistent-pol.exe"));
            assert!(dir.join("crystal.toml").is_file());
            let snap = engine.snapshot();
            assert!(snap.settings.light_theme);
            assert!(snap.settings.privacy_mode);
            assert!(snap.settings.pre_sign_in);
            assert!(snap.settings.keep_signed_in);
            assert!(snap.settings.close_games_instantly);
            assert!(!snap.settings.show_lookbar);
            assert_eq!(snap.settings.ah_server, "Odin");
            assert_eq!(snap.settings.default_windower_profile.as_deref(), Some("dyna_prof"));
            assert!(snap.settings.launch_companions);
            assert_eq!(snap.settings.companion_programs.len(), 1);
            assert!(snap.settings.auto_relaunch_crashes);
            assert_eq!(snap.settings.backup_keep_count, 18);
            assert!(!snap.settings.backup_before_update);
            assert!(snap.settings.mute_bg_boxes);
            assert!(snap.settings.discord_rpc);
            assert!(!snap.settings.record_playtime);
            assert_eq!(
                snap.settings.hotkeys.cycle_next,
                Some(KeyBinding::new(
                    crate::hotkeys::MOD_MASK_CTRL | crate::hotkeys::MOD_MASK_ALT,
                    0x78
                ))
            );

            // Mutate a setting after migration (toggle dark theme back on).
            engine.dispatch(EngineAction::ToggleTheme);
            assert!(!engine.snapshot().settings.light_theme);
        }

        // Second boot: `crystal.toml` now exists -> v1 Data\ is untouched AND must NOT overwrite edits!
        assert!(v1_data.join("settings.json").is_file());
        let engine2 = Engine::new(dir.clone(), PathBuf::from("nonexistent-pol.exe"));
        let snap2 = engine2.snapshot();
        assert!(!snap2.settings.light_theme, "subsequent launch must keep user edits");
        assert_eq!(snap2.settings.ah_server, "Odin");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn windows_dpapi_first_boot_migrates_v1_2_9_vault_and_settings_end_to_end() {
        fn push_str(buf: &mut Vec<u8>, s: &str) {
            buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
            buf.extend_from_slice(s.as_bytes());
        }

        let dir = std::env::temp_dir().join(format!(
            "crystal-win-dpapi-v1-{}",
            rand::random::<u64>()
        ));
        let v1_data = dir.join("Data");
        std::fs::create_dir_all(&v1_data).unwrap();

        // Build an authentic XIAC003 plaintext vault and seal it with real Windows DPAPI.
        let mut plain = Vec::new();
        plain.extend_from_slice(b"XIAC003\n");
        plain.extend_from_slice(&1u32.to_le_bytes());
        plain.push(1); // Retail
        plain.push(0); // US
        push_str(&mut plain, "WinHero");
        push_str(&mut plain, "");
        push_str(&mut plain, "ABCD1234");
        push_str(&mut plain, "PolSecret!");
        push_str(&mut plain, "win_se_user");
        push_str(&mut plain, "SeSecret!");
        plain.push(2); // Windower
        push_str(&mut plain, "");
        push_str(&mut plain, "default");
        push_str(&mut plain, "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ");

        let sealed = crate::vault::dpapi_protect(&plain).expect("Windows DPAPI protect");
        std::fs::write(v1_data.join("accounts.dpapi"), &sealed).unwrap();

        let key = crate::import::crystal_v1_account_key(true, "", "ABCD1234");
        std::fs::write(
            v1_data.join("settings.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "selected_accounts": [&key],
                "account_order": [&key],
                "account_groups": [{ "name": "WinGroup", "keys": [&key] }],
                "account_auto_login": { &key: { "enabled": true, "character_slot": 2 } },
                "auto_sign_in": true,
                "account_no_otp": [&key],
                "ah_server": "Bahamut"
            }))
            .unwrap(),
        )
        .unwrap();

        let engine = Engine::new(dir.clone(), PathBuf::from("nonexistent-pol.exe"));
        let snap = engine.snapshot();
        assert_eq!(snap.accounts.len(), 1);
        assert_eq!(snap.accounts[0].raw_name, "WinHero");
        assert_eq!(snap.accounts[0].pol_id, "ABCD1234");
        assert_eq!(snap.accounts[0].auto_login_slot, Some(2));
        assert_eq!(snap.accounts[0].pre_sign_in, Some(true));
        assert!(snap.accounts[0].has_saved_credentials);
        assert!(snap.accounts[0].has_totp);
        assert_eq!(snap.groups.len(), 1);
        assert_eq!(snap.groups[0].name, "WinGroup");
        assert_eq!(snap.settings.ah_server, "Bahamut");

        // Verify the sealed 1.3.0 vault.bin reloads with every secret intact.
        let reloaded_vault = CredentialVault::load_or_default(&dir).expect("reload vault.bin");
        let creds = reloaded_vault
            .get(&snap.accounts[0].id)
            .expect("migrated credentials");
        assert_eq!(creds.se_id, "win_se_user");
        assert_eq!(creds.se_password, "SeSecret!");
        assert_eq!(creds.pol_password, "PolSecret!");
        assert_eq!(
            creds.totp_secret.as_deref(),
            Some("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ")
        );
        // Original 1.2.9 file stays untouched.
        assert_eq!(std::fs::read(v1_data.join("accounts.dpapi")).unwrap(), sealed);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zero_alloc_getters_visibility_telemetry_and_debounced_window_save() {
        let dir = std::env::temp_dir().join(format!(
            "crystal-vis-telemetry-{}",
            rand::random::<u64>()
        ));
        let mut engine = new_seeded_for_test(dir.clone());
        let acc_id = engine.config.accounts[0].id.clone();

        // Zero-alloc getters track session lamps & settings accurately without snapshot().
        assert_eq!(engine.running_count(), 0);
        assert!(!engine.any_working());
        assert_eq!(
            engine.controller_navigation_enabled(),
            engine.config.settings.controller_navigation
        );
        engine.dispatch(EngineAction::ToggleControllerNavigation);
        assert_eq!(
            engine.controller_navigation_enabled(),
            engine.snapshot().settings.controller_navigation
        );

        {
            let sess = engine.sessions.entry(acc_id.clone()).or_default();
            sess.lamp = AccountLamp::Working;
            sess.pre_signing_in = true;
        }
        assert_eq!(engine.running_count(), 0);
        assert!(engine.any_working());

        {
            let sess = engine.sessions.get_mut(&acc_id).unwrap();
            sess.pre_signing_in = false;
            sess.lamp = AccountLamp::Game;
        }
        assert_eq!(engine.running_count(), 1);
        assert!(!engine.any_working());

        // Wire a synthetic event channel to test visibility-gated telemetry repaints.
        let (tx, rx) = mpsc::channel();
        engine.evt_rx = rx;
        engine.linux_compositor = None; // exercise DirectWin32 remember_windows path deterministically
        engine.config.settings.remember_windows = true;
        // Drain any background startup channel noise first.
        let _ = engine.poll_events_with_visibility(false);

        // 1. First frame arrival (0 -> 1) always marks dirty, even when hidden/unfocused.
        let t1 = Telemetry {
            fps: 59.6,
            frame_count: 1,
            focused: true,
            window_hidden: false,
            gpu_draw_skipped: false,
            window_rect: Some((120, 80, 1280, 720)),
            window_title: None,
        };
        tx.send(SessionEvent {
            account_id: acc_id.clone(),
            event: HostEvent::Telemetry(t1),
        })
        .unwrap();
        assert!(engine.poll_events_with_visibility(false));

        // 2. Routine 1 Hz FPS tick while UI is hidden/unfocused MUST NOT mark dirty.
        let t2 = Telemetry {
            fps: 60.4,
            frame_count: 61,
            focused: true,
            window_hidden: false,
            gpu_draw_skipped: false,
            window_rect: Some((120, 80, 1280, 720)),
            window_title: None,
        };
        tx.send(SessionEvent {
            account_id: acc_id.clone(),
            event: HostEvent::Telemetry(t2),
        })
        .unwrap();
        assert!(
            !engine.poll_events_with_visibility(false),
            "routine 1 Hz FPS jitter while unfocused must not trigger GPUI repaint"
        );

        // Settled window_rect (second identical tick >= 60 frames) updates memory & arms debounced save.
        let t3 = Telemetry {
            fps: 59.9,
            frame_count: 121,
            focused: true,
            window_hidden: false,
            gpu_draw_skipped: false,
            window_rect: Some((120, 80, 1280, 720)),
            window_title: None,
        };
        tx.send(SessionEvent {
            account_id: acc_id.clone(),
            event: HostEvent::Telemetry(t3.clone()),
        })
        .unwrap();
        assert!(!engine.poll_events_with_visibility(false));
        assert_eq!(
            engine.config.accounts[0].virtual_config.window_pos,
            Some((120, 80))
        );
        assert_eq!(
            engine.config.accounts[0].virtual_config.window_size,
            Some((1280, 720))
        );
        assert!(
            engine.pending_layout_save_due.is_some(),
            "remember_windows should debounce crystal.toml writes instead of syncing synchronously"
        );
        // Persisted file does not yet contain the newly remembered rect before debounce expires.
        let on_disk_before = LauncherConfig::load_or_default(&dir).unwrap();
        assert_ne!(
            on_disk_before.accounts[0].virtual_config.window_pos,
            Some((120, 80))
        );
        // Once debounce expires, poll_events flushes it cleanly to disk.
        engine.pending_layout_save_due = Some(Instant::now() - Duration::from_millis(10));
        let _ = engine.poll_events_with_visibility(false);
        assert!(engine.pending_layout_save_due.is_none());
        let on_disk_after = LauncherConfig::load_or_default(&dir).unwrap();
        assert_eq!(
            on_disk_after.accounts[0].virtual_config.window_pos,
            Some((120, 80))
        );

        // 3. Focus/hidden/draw-skip transitions always mark dirty even while UI is unfocused.
        let t4 = Telemetry {
            focused: false,
            gpu_draw_skipped: true,
            ..t3
        };
        tx.send(SessionEvent {
            account_id: acc_id.clone(),
            event: HostEvent::Telemetry(t4.clone()),
        })
        .unwrap();
        assert!(engine.poll_events_with_visibility(false));

        // 4. When UI is visible, rounded FPS changes mark dirty while sub-integer jitter does not.
        let t5 = Telemetry {
            fps: 59.7, // still rounds to 60 (same as 59.9)
            frame_count: 181,
            ..t4
        };
        tx.send(SessionEvent {
            account_id: acc_id.clone(),
            event: HostEvent::Telemetry(t5.clone()),
        })
        .unwrap();
        assert!(!engine.poll_events_with_visibility(true));

        let t6 = Telemetry {
            fps: 58.1, // rounds to 58 != 60
            frame_count: 241,
            ..t5
        };
        tx.send(SessionEvent {
            account_id: acc_id,
            event: HostEvent::Telemetry(t6),
        })
        .unwrap();
        assert!(engine.poll_events_with_visibility(true));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wrapper_mismatch_blocks_unwrapped_reuse_and_snapshot_uses_cached_fs_probes() {
        let dir = std::env::temp_dir().join(format!(
            "crystal-wrapper-cache-{}",
            rand::random::<u64>()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fake_host = dir.join("pol.exe");
        std::fs::write(&fake_host, b"MZ-FAKE-HOST").unwrap();

        let mut engine = Engine::new(dir.clone(), fake_host.clone());
        seed_starter_workspace(&mut engine.config);
        let acc_id = engine.config.accounts[0].id.clone();
        let inst_id = engine.config.accounts[0].install_id.clone();
        let fake_ffxi = dir.join("ffxi");
        let fake_pol = dir.join("pol");
        std::fs::create_dir_all(&fake_ffxi).unwrap();
        std::fs::create_dir_all(&fake_pol).unwrap();
        if let Some(inst) = engine
            .config
            .installations
            .iter_mut()
            .find(|i| i.id == inst_id)
        {
            inst.ffxi_dir = fake_ffxi.to_string_lossy().into_owned();
            inst.pol_dir = fake_pol.to_string_lossy().into_owned();
            inst.wrapper = GraphicsWrapper::DgVoodoo2;
        }
        engine.refresh_fs_probe_cache();

        // 1. Warm standby must NOT park an unwrapped host when DgVoodoo2 is selected but not installed.
        engine.maybe_park_warm_standby_for_install(&inst_id);
        assert!(
            !engine.sessions.get(&acc_id).is_some_and(|s| s.parked),
            "warm standby must skip parking when dgVoodoo2 is missing"
        );

        // 2. Even if a session was previously marked signed-in/parked on Native, switching the
        //    installation to DgVoodoo2 refuses to reuse it and surfaces actionable status.
        {
            let sess = engine.sessions.entry(acc_id.clone()).or_default();
            sess.signed_in = true;
            sess.lamp = AccountLamp::SignedIn;
            sess.host_wrapper = GraphicsWrapper::Native;
        }
        engine.launch_index(0);
        assert_eq!(engine.sessions[&acc_id].lamp, AccountLamp::Error);
        assert_eq!(
            engine.sessions[&acc_id].status_text,
            "Install dgVoodoo2 in Settings -> Graphics"
        );

        // 3. snapshot() reads cached FS probe booleans (zero disk stats): staging dgVoodoo2 on disk
        //    does not flip snapshot().dgvoodoo_installed until refresh_fs_probe_cache() runs.
        assert!(!engine.snapshot().dgvoodoo_installed);
        let dg_dir = graphics::dgvoodoo_dir(&dir);
        std::fs::create_dir_all(&dg_dir).unwrap();
        std::fs::write(dg_dir.join("D3D8.dll"), b"MZ-DG").unwrap();
        std::fs::write(dg_dir.join("dgVoodoo.conf"), b"[DirectX]\nVRAM = 1024\n").unwrap();
        std::fs::write(dg_dir.join("pol.exe"), b"MZ-FAKE-HOST").unwrap();
        assert!(
            !engine.snapshot().dgvoodoo_installed,
            "snapshot() must read cached_dgvoodoo_installed rather than hitting disk"
        );
        engine.refresh_fs_probe_cache();
        assert!(engine.snapshot().dgvoodoo_installed);

        // 4. resolve_wrapper_host returns the synchronized dgVoodoo2 pol.exe when installed.
        let inst = engine
            .config
            .installations
            .iter()
            .find(|i| i.id == inst_id)
            .cloned()
            .unwrap();
        let resolved = engine.resolve_wrapper_host(&inst).expect("wrapper host");
        assert_eq!(resolved.as_deref(), Some(dg_dir.join("pol.exe").as_path()));

        // 5. Same gating & FS probe cache applies for GraphicsWrapper::XIris.
        if let Some(i) = engine
            .config
            .installations
            .iter_mut()
            .find(|i| i.id == inst_id)
        {
            i.wrapper = GraphicsWrapper::XIris;
        }
        engine.launch_index(0);
        assert_eq!(engine.sessions[&acc_id].lamp, AccountLamp::Error);
        assert_eq!(
            engine.sessions[&acc_id].status_text,
            "Install XIris in Settings -> Graphics"
        );
        assert!(!engine.snapshot().xiris_installed);
        let xi_dir = graphics::xiris_dir(&dir);
        std::fs::create_dir_all(&xi_dir).unwrap();
        std::fs::write(xi_dir.join("d3d8.dll"), b"MZ-XIRIS").unwrap();
        std::fs::write(xi_dir.join("xiris-helper.exe"), b"MZ-HELPER").unwrap();
        std::fs::write(xi_dir.join("pol.exe"), b"MZ-FAKE-HOST").unwrap();
        std::fs::write(
            xi_dir.join("xiris-manifest.json"),
            r#"{"version":"v1.0.3","asset_name":"XIris-1.0.3.zip","files":[]}"#,
        )
        .unwrap();
        assert!(!engine.snapshot().xiris_installed);
        engine.refresh_fs_probe_cache();
        let snap = engine.snapshot();
        assert!(snap.xiris_installed);
        assert_eq!(snap.xiris_version.as_deref(), Some("v1.0.3"));
        let inst_xiris = engine
            .config
            .installations
            .iter()
            .find(|i| i.id == inst_id)
            .cloned()
            .unwrap();
        let resolved_xi = engine.resolve_wrapper_host(&inst_xiris).expect("xiris host");
        assert_eq!(resolved_xi.as_deref(), Some(xi_dir.join("pol.exe").as_path()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn heal_windows_legacy_dxvk_migrates_early_1_3_0_without_user_deleting_files() {
        let root = std::env::temp_dir().join(format!("crystal-heal-130-{}", rand::random::<u64>()));
        let v1_data = root.join("Data");
        let v1_dg = root.join("Runtime").join("dgvoodoo").join("2.87.6");
        std::fs::create_dir_all(&v1_data).unwrap();
        std::fs::create_dir_all(&v1_dg).unwrap();
        std::fs::write(v1_data.join("settings.json"), r#"{"dgvoodoo": true}"#).unwrap();
        let mut fake_pe = vec![0u8; 128];
        fake_pe[0..2].copy_from_slice(b"MZ");
        fake_pe[0x3C..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        fake_pe[0x40..0x44].copy_from_slice(b"PE\0\0");
        std::fs::write(v1_dg.join("D3D8.dll"), &fake_pe).unwrap();
        std::fs::write(
            v1_dg.join("dgVoodoo.conf"),
            "[DirectX]\nVRAM = 1024\nFastVideoMemoryAccess = true\n",
        )
        .unwrap();
        let fake_host = root.join("runtime").join("pol.exe");
        std::fs::create_dir_all(fake_host.parent().unwrap()).unwrap();
        std::fs::write(&fake_host, b"MZ-HOST").unwrap();

        let logs = LogRing::new(64);
        let mut cfg = LauncherConfig::default();
        seed_starter_workspace(&mut cfg);
        cfg.installations[0].wrapper = GraphicsWrapper::DxvkD3d8;
        cfg.accounts[1].id = "cv1-alt".into();
        cfg.accounts[1].eco = EcoMode::default_zero_gpu();
        cfg.accounts[1].block_unfocused_pad = true;

        // Case A0: Untrusted/synthetic 1.2.9 D3D8.dll is rejected -> upgrades DxvkD3d8 -> DgVoodoo2 and requests verified auto-install.
        let (changed_untrusted, auto_untrusted) =
            heal_windows_legacy_dxvk_config(&mut cfg, &root, &fake_host, Some(&v1_data), &logs);
        assert!(changed_untrusted);
        assert!(
            auto_untrusted,
            "unverified 1.2.9 D3D8.dll must not be copied without official SHA-256"
        );
        assert!(!graphics::dgvoodoo_installed(&graphics::dgvoodoo_dir(&root)));

        // Case A: Already-staged managed dgVoodoo2 switches DxvkD3d8 -> DgVoodoo2 without redundant download and restores cv1-* ZeroGpu -> Full.
        let staged_dg = graphics::dgvoodoo_dir(&root);
        std::fs::create_dir_all(&staged_dg).unwrap();
        std::fs::write(staged_dg.join("D3D8.dll"), &fake_pe).unwrap();
        std::fs::write(staged_dg.join("pol.exe"), b"MZ-HOST").unwrap();
        std::fs::write(staged_dg.join("dgVoodoo.conf"), "[DirectX]\nVRAM = 1024\n").unwrap();
        cfg.installations[0].wrapper = GraphicsWrapper::DxvkD3d8;
        cfg.accounts[1].eco = EcoMode::default_zero_gpu();
        cfg.accounts[1].block_unfocused_pad = true;
        let (changed, auto_install) =
            heal_windows_legacy_dxvk_config(&mut cfg, &root, &fake_host, Some(&v1_data), &logs);
        assert!(changed);
        assert!(!auto_install, "staged dgVoodoo2 already present");
        assert_eq!(cfg.installations[0].wrapper, GraphicsWrapper::DgVoodoo2);
        assert_eq!(cfg.accounts[1].eco, EcoMode::Full);
        assert!(!cfg.accounts[1].block_unfocused_pad);
        assert!(graphics::dgvoodoo_installed(&graphics::dgvoodoo_dir(&root)));

        // Re-running is a no-op so user's subsequent Eco/wrapper choices are preserved.
        cfg.accounts[1].eco = EcoMode::default_zero_gpu();
        let (changed_again, auto_again) =
            heal_windows_legacy_dxvk_config(&mut cfg, &root, &fake_host, Some(&v1_data), &logs);
        assert!(!changed_again);
        assert!(!auto_again);
        assert_eq!(cfg.accounts[1].eco, EcoMode::default_zero_gpu());

        // Case B: Early 1.3.0 with DxvkD3d8 and NO local dgVoodoo2 cache -> upgrades to DgVoodoo2 + auto-installs.
        let root_b = root.join("case-b");
        std::fs::create_dir_all(&root_b).unwrap();
        cfg.installations[0].wrapper = GraphicsWrapper::DxvkD3d8;
        let (changed_b, auto_b) =
            heal_windows_legacy_dxvk_config(&mut cfg, &root_b, &fake_host, None, &logs);
        assert!(changed_b);
        assert!(auto_b, "should auto-install dgVoodoo2 when no local 1.2.9 cache exists");
        assert_eq!(cfg.installations[0].wrapper, GraphicsWrapper::DgVoodoo2);

        // Case C: 1.2.9 explicitly had `"dgvoodoo": false` -> switches DxvkD3d8 -> Native without auto-install.
        let v1_off = root.join("v1-off").join("Data");
        std::fs::create_dir_all(&v1_off).unwrap();
        std::fs::write(v1_off.join("settings.json"), "\u{feff}{\"dgvoodoo\": false}").unwrap();
        cfg.installations[0].wrapper = GraphicsWrapper::DxvkD3d8;
        let (changed_c, auto_c) =
            heal_windows_legacy_dxvk_config(&mut cfg, &root_b, &fake_host, Some(&v1_off), &logs);
        assert!(changed_c);
        assert!(!auto_c);
        assert_eq!(cfg.installations[0].wrapper, GraphicsWrapper::Native);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn custom_game_dir_proton_override_totp_clear_cpl_sha_privacy_and_reattach_guards() {
        let dir = std::env::temp_dir().join(format!(
            "crystal-engine-hardening-{}",
            rand::random::<u64>()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut engine = new_seeded_for_test(dir.clone());

        // 1. SetCustomGameDir resolves SquareEnix parent folder -> FFXI + PlayOnlineViewer
        let se_parent = dir.join("SquareEnix");
        let ffxi_dir = se_parent.join("FINAL FANTASY XI");
        let pol_dir = se_parent.join("PlayOnlineViewer");
        std::fs::create_dir_all(&ffxi_dir).unwrap();
        std::fs::create_dir_all(&pol_dir).unwrap();
        std::fs::write(ffxi_dir.join("FFXiMain.dll"), b"MZ").unwrap();
        std::fs::write(pol_dir.join("polcore.dll"), b"MZ").unwrap();
        engine.dispatch(EngineAction::SetCustomGameDir(se_parent));
        let inst_id = engine.config.installations[0].id.clone();
        assert_eq!(
            PathBuf::from(&engine.config.installations[0].ffxi_dir),
            ffxi_dir
        );
        assert_eq!(
            PathBuf::from(&engine.config.installations[0].pol_dir),
            pol_dir
        );

        // 2. SetInstallProtonPath normalizes `<runner>/proton` file to `<runner>` directory
        let runner_dir = dir.join("GE-Proton10-4");
        std::fs::create_dir_all(&runner_dir).unwrap();
        let proton_file = runner_dir.join("proton");
        std::fs::write(&proton_file, b"#!/usr/bin/env python3\n").unwrap();
        engine.dispatch(EngineAction::SetInstallProtonPath {
            install_id: inst_id.clone(),
            path: Some(proton_file.to_string_lossy().into_owned()),
        });
        assert_eq!(
            engine.config.installations[0].proton_path.as_deref(),
            Some(runner_dir.to_string_lossy().as_ref())
        );

        // 3. ResetAccountSoundDefaults restores audio/interface keys while preserving custom resolution
        engine.dispatch(EngineAction::SetAccountResolution {
            idx: 0,
            width: 3440,
            height: 1440,
        });
        engine.dispatch(EngineAction::ToggleAccountSound(0));
        assert!(!engine.snapshot().accounts[0].sound_enabled);
        engine.dispatch(EngineAction::ResetAccountSoundDefaults(0));
        let s_snd = engine.snapshot();
        assert!(s_snd.accounts[0].sound_enabled);
        assert_eq!(s_snd.accounts[0].resolution, (3440, 1440));

        // 4. SaveAccountCredentials clears TOTP on Some("") while preserving passwords
        engine.vault.access_error = Some("test-session-only".into());
        engine.dispatch(EngineAction::SaveAccountCredentials {
            idx: 0,
            creds: {
                let mut c = AccountCredentials::default();
                c.se_id = "hero_se".into();
                c.se_password = "SePassword123".into();
                c.pol_password = "PolPassword123".into();
                c.totp_secret = Some("JBSWY3DPEHPK3PXP".into());
                c
            },
        });
        assert!(engine.snapshot().accounts[0].has_totp);
        engine.dispatch(EngineAction::SaveAccountCredentials {
            idx: 0,
            creds: {
                let mut c = AccountCredentials::default();
                c.totp_secret = Some("   ".into());
                c
            },
        });
        assert!(!engine.snapshot().accounts[0].has_totp);
        assert_eq!(
            engine.vault.get("main").map(|c| c.se_password.as_str()),
            Some("SePassword123")
        );

        // 5. OpenDgVoodooCpl blocks untrusted executable SHA-256
        let dg_dir = graphics::dgvoodoo_dir(&dir);
        std::fs::create_dir_all(&dg_dir).unwrap();
        std::fs::write(dg_dir.join("dgVoodooCpl.exe"), b"MZ-UNTRUSTED").unwrap();
        engine.dispatch(EngineAction::OpenDgVoodooCpl);
        assert!(
            engine
                .logs
                .snapshot()
                .iter()
                .any(|e| e.message.contains("Blocked dgVoodooCpl.exe launch: SHA-256 mismatch"))
        );

        // 6. ReShade state reconciliation & preset name preservation on RemoveDgVoodoo
        engine.config.settings.reshade_enabled = true;
        engine.config.settings.reshade_preset_name = Some("MyPreset.ini".into());
        std::fs::write(dg_dir.join("dxgi.dll.disabled"), b"MZ-RESHADE").unwrap();
        std::fs::write(dg_dir.join("CrystalPreset.ini"), b"Techniques=LumaSharpen\n").unwrap();
        engine.refresh_fs_probe_cache();
        assert!(
            !engine.config.settings.reshade_enabled,
            "dxgi.dll.disabled on disk must reconcile reshade_enabled to false"
        );
        engine.dispatch(EngineAction::RemoveDgVoodoo);
        assert_eq!(
            engine.config.settings.reshade_preset_name.as_deref(),
            Some("MyPreset.ini")
        );

        // 7. Reattached session ignores Parked stage transition
        let (tx, rx) = mpsc::channel();
        engine.evt_rx = rx;
        {
            let sess = engine.sessions.entry("main".into()).or_default();
            sess.lamp = AccountLamp::Game;
            sess.reattached = true;
        }
        tx.send(SessionEvent {
            account_id: "main".into(),
            event: HostEvent::Stage(RuntimeStage::Parked),
        })
        .unwrap();
        let _ = engine.poll_events();
        assert!(!engine.sessions["main"].parked);

        // 8. Privacy mode masks pol_id, groups, crashed entries, social state, and log lines
        engine.dispatch(EngineAction::SaveAccountGroup("Main6Box".into()));
        engine.crashed.push(CrashedAccountView {
            account_id: "main".into(),
            display_name: "Main".into(),
            reason: "Main ABCD1234 exited".into(),
            relaunch_in_secs: None,
        });
        engine.social_state = PolSocialState::SignedIn {
            account_id: "main".into(),
            pol_id: "ABCD1234".into(),
            updated_at: "12:00:00".into(),
            endpoint_note: "ok".into(),
        };
        engine.dispatch(EngineAction::SocialAddFriend("Metzli".into()));
        engine.logs.info("test", "Account Main ABCD1234 hero_se Metzli");
        engine.dispatch(EngineAction::TogglePrivacy);
        let priv_snap = engine.snapshot();
        assert_eq!(priv_snap.accounts[0].pol_id, "••••••••");
        assert_eq!(priv_snap.groups[0].name, "Group 1");
        assert_eq!(priv_snap.crashed[0].display_name, "Account 1");
        assert!(!priv_snap.crashed[0].reason.contains("ABCD1234"));
        assert!(matches!(
            priv_snap.social.state,
            PolSocialState::SignedIn { ref pol_id, .. } if pol_id == "••••••••"
        ));
        assert!(!priv_snap.social.friends[0].id.contains("metzli"));
        assert!(
            !priv_snap
                .logs
                .iter()
                .any(|e| e.message.contains("ABCD1234") || e.message.contains("hero_se"))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
