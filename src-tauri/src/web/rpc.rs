use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use axum::http::StatusCode;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::app_config::{AppType, McpServer};
use crate::commands::{CurrentProfileIds, ProfileDto, ProfilesResponse};
use crate::error::AppError;
use crate::services::model_pricing::ModelPricingInfo;
use crate::services::usage_stats::LogFilters;
use crate::prompt::Prompt;
use crate::provider::{Provider, ProviderMeta, UniversalProvider};
use crate::services::pi_prompt_files::{PiPromptFileKind, PiPromptFileService, PiPromptTemplateService};
use crate::services::profile::{ProfileScope, ProfileService};
use crate::services::prompt::PromptService;
use crate::services::provider::icon;
use crate::services::provider::EditorSave;
use crate::services::skill::{
    DiscoverableSkill, ImportSkillSelection, SkillRepo, SkillService, SkillStorageLocation,
};
use crate::services::McpService;
use crate::settings::{get_settings, get_settings_for_frontend, update_settings, AppSettings};
use crate::store::AppState;
use crate::web::auth::AuthStore;
use crate::web::events::EventBus;

pub struct WebCtx {
    pub state: AppState,
    pub auth: AuthStore,
    pub events: EventBus,
    pub config_dir: PathBuf,
    pub skills: Arc<SkillService>,
    pub copilot: Arc<tokio::sync::RwLock<crate::proxy::providers::copilot_auth::CopilotAuthManager>>,
    pub xai: Arc<tokio::sync::RwLock<crate::proxy::providers::xai_oauth_auth::XaiOAuthManager>>,
    pub kimi: crate::services::kimi_oauth::KimiOAuthManager,
    pub agy: Arc<crate::services::agy_account::AgyAccountManager>,
    pub claude_accounts: Arc<crate::services::claude_account::ClaudeAccountManager>,
    pub codebuddy_accounts: Arc<crate::services::codebuddy_account::CodebuddyAccountManager>,
    pub qoder_auth: crate::commands::QoderAuthState,
    pub desktop_apps: crate::services::desktop_app::DesktopApps,
    pub stepcode_accounts: Arc<crate::services::stepcode_account::StepCodeAccountManager>,
    pub grokbuild_desktop_accounts:
        Arc<crate::services::grokbuild_desktop_account::GrokBuildDesktopAccountManager>,
}

#[derive(Debug)]
pub enum RpcError {
    BadRequest(String),
    Unsupported(String),
    Internal(String),
}

impl RpcError {
    pub fn parts(&self) -> (StatusCode, &'static str, String) {
        match self {
            RpcError::BadRequest(message) => {
                (StatusCode::BAD_REQUEST, "bad_request", message.clone())
            }
            RpcError::Unsupported(command) => (
                StatusCode::NOT_IMPLEMENTED,
                "unsupported",
                format!("命令 `{command}` 尚未在 Web 模式中实现"),
            ),
            RpcError::Internal(message) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "internal", message.clone())
            }
        }
    }
}

impl From<crate::error::AppError> for RpcError {
    fn from(error: crate::error::AppError) -> Self {
        RpcError::Internal(error.to_string())
    }
}

impl From<String> for RpcError {
    fn from(error: String) -> Self {
        RpcError::Internal(error)
    }
}

impl From<anyhow::Error> for RpcError {
    fn from(error: anyhow::Error) -> Self {
        RpcError::Internal(error.to_string())
    }
}

impl From<rusqlite::Error> for RpcError {
    fn from(error: rusqlite::Error) -> Self {
        RpcError::Internal(error.to_string())
    }
}

fn arg<T: DeserializeOwned>(args: &Value, name: &str) -> Result<T, RpcError> {
    let value = args
        .get(name)
        .cloned()
        .ok_or_else(|| RpcError::BadRequest(format!("缺少参数: {name}")))?;
    serde_json::from_value(value)
        .map_err(|e| RpcError::BadRequest(format!("参数 {name} 格式错误: {e}")))
}

fn optional_arg<T: DeserializeOwned>(args: &Value, name: &str) -> Result<Option<T>, RpcError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|e| RpcError::BadRequest(format!("参数 {name} 格式错误: {e}"))),
    }
}

fn app_type(app: &str) -> Result<AppType, RpcError> {
    AppType::from_str(app).map_err(|e| RpcError::BadRequest(e.to_string()))
}

/// 上游 DAO 已统一收 `&AppType`；把字符串参数就地转换，保持原有 BadRequest 语义。
use crate::commands::QUOTA_REUSE_INTERACTIVE;

fn app_type_of(app: &str) -> Result<AppType, RpcError> {
    app_type(app)
}

/// 各应用的配置目录（对齐 commands::config::app_config_dir）。
fn app_config_dir_for(app: AppType) -> std::path::PathBuf {
    match app {
        AppType::Claude => crate::config::get_claude_config_dir(),
        AppType::Codex => crate::codex_config::get_codex_config_dir(),
        AppType::Gemini => crate::gemini_config::get_gemini_dir(),
        AppType::GrokBuild => crate::grok_config::get_grok_config_dir(),
        AppType::OpenCode => crate::opencode_config::get_opencode_dir(),
        AppType::OpenClaw => crate::openclaw_config::get_openclaw_dir(),
        AppType::Hermes => crate::hermes_config::get_hermes_dir(),
        AppType::Pi => crate::pi_config::get_pi_agent_dir().unwrap_or_default(),
        AppType::Mcode => crate::mcode_config::config_path()
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_default(),
        AppType::Kimi => crate::kimi_config::data_dir(),
        AppType::Dsh => crate::dsh_config::data_dir(),
        AppType::Agy => crate::agy_config::agy_dir(),
        AppType::Omp => crate::omp_config::get_omp_agent_dir().unwrap_or_default(),
        AppType::Copilot => crate::copilot_config::copilot_dir(),
        AppType::WorkBuddy => crate::workbuddy_config::data_dir(),
        AppType::ClaudeDesktop => crate::claude_desktop_config::get_config_library_path()
            .unwrap_or_default(),
        // web-fork: new upstream apps; web manages them like other CLIs
        AppType::Codebuddy => crate::config::get_claude_config_dir(),
        AppType::ZCode => crate::config::get_claude_config_dir(),
        AppType::Qoder => crate::qoder_config::data_dir(crate::settings::QoderEdition::default()),
        AppType::StepCode => crate::stepcode_config::get_stepcode_config_root().unwrap_or_default(),
    }
}

/// Web 模式下按需构造 WorkBuddy 账号管理器（桌面端在启动时 manage 一次）。
fn workbuddy_manager() -> std::sync::Arc<crate::services::workbuddy_account::WorkBuddyAccountManager>
{
    std::sync::Arc::new(crate::services::workbuddy_account::WorkBuddyAccountManager::new(
        crate::config::get_app_config_dir(),
    ))
}

/// 读 `~/.copilot/config.json` 的 `lastLoggedInUser`（对齐 commands::copilot::copilot_cli_login）。
fn copilot_cli_login() -> Option<(String, String)> {
    let path = crate::copilot_config::copilot_dir().join("config.json");
    let config = crate::copilot_config::read_json_document(&path).ok()??;
    let user = config.get("lastLoggedInUser")?;
    let login = user.get("login")?.as_str()?.trim().to_string();
    if login.is_empty() {
        return None;
    }
    let host = user
        .get("host")
        .and_then(|value| value.as_str())
        .unwrap_or("https://github.com");
    let domain = url::Url::parse(host)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_else(|| host.trim().trim_end_matches('/').to_string());
    Some((login, domain))
}

fn uuid_v4() -> String {
    // 简单的时间+随机请求 id，仅用于会话正文搜索的取消标记。
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!("web-{nanos}-{:x}", std::process::id())
}

/// WorkBuddy 收录结果（对齐 commands::workbuddy_account::WorkBuddyImportResult）。
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkBuddyImportPayload {
    pub account: crate::commands::ManagedAuthAccount,
    pub created: bool,
}

fn require_proxy_app(app: &str) -> Result<AppType, RpcError> {
    let app_type = app_type(app)?;
    if !app_type.spec().local_proxy {
        return Err(RpcError::BadRequest(format!(
            "{} 不支持本地路由",
            app_type.as_str()
        )));
    }
    Ok(app_type)
}

fn require_mode_app(app: &str) -> Result<AppType, RpcError> {
    let app_type = app_type(app)?;
    if !app_type.spec().route_mode {
        return Err(RpcError::BadRequest(format!(
            "{} 不支持本地路由",
            app_type.as_str()
        )));
    }
    Ok(app_type)
}

#[allow(deprecated)]
pub async fn dispatch(ctx: &WebCtx, command: &str, args: Value) -> Result<Value, RpcError> {
    match command {
        "get_init_error" => Ok(serde_json::to_value(crate::init_status::get_init_error())
            .map_err(|e| RpcError::Internal(e.to_string()))?),
        "get_settings" => Ok(serde_json::to_value(get_settings_for_frontend())
            .map_err(|e| RpcError::Internal(e.to_string()))?),
        "save_settings" => save_settings(ctx, args).await,
        "get_providers" => {
            let app = arg::<String>(&args, "app")?;
            let providers = crate::services::ProviderService::list(&ctx.state, app_type(&app)?)?;
            Ok(serde_json::to_value(providers).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_current_provider" => {
            let app = arg::<String>(&args, "app")?;
            let current =
                crate::services::ProviderService::current(&ctx.state, app_type(&app)?)?;
            Ok(json!(current))
        }
        "get_universal_providers" => {
            let providers = crate::services::ProviderService::list_universal(&ctx.state)?;
            Ok(serde_json::to_value(providers).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "add_provider" => {
            let app = arg::<String>(&args, "app")?;
            let provider = arg::<Provider>(&args, "provider")?;
            let add_to_live = args
                .get("addToLive")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let editor_save = optional_arg::<EditorSave>(&args, "editorSave")?;
            let added = crate::services::ProviderService::add_from_editor(
                &ctx.state,
                app_type(&app)?,
                provider,
                add_to_live,
                editor_save,
            )?;
            Ok(json!(added))
        }
        "update_provider" => {
            let app = arg::<String>(&args, "app")?;
            let provider = arg::<Provider>(&args, "provider")?;
            let original_id = optional_arg::<String>(&args, "originalId")?;
            let editor_save = optional_arg::<EditorSave>(&args, "editorSave")?;
            let updated = crate::services::ProviderService::update_from_editor(
                &ctx.state,
                app_type(&app)?,
                original_id.as_deref(),
                provider,
                editor_save,
            )?;
            Ok(json!(updated))
        }
        "delete_provider" => {
            let app = arg::<String>(&args, "app")?;
            let id = arg::<String>(&args, "id")?;
            crate::services::ProviderService::delete(&ctx.state, app_type(&app)?, &id)?;
            Ok(json!(true))
        }
        "remove_provider_from_live_config" => {
            let app = arg::<String>(&args, "app")?;
            let id = arg::<String>(&args, "id")?;
            crate::services::ProviderService::remove_from_live_config(
                &ctx.state,
                app_type(&app)?,
                &id,
            )?;
            Ok(json!(true))
        }
        "add_provider_to_live_config" => {
            let app = arg::<String>(&args, "app")?;
            let id = arg::<String>(&args, "id")?;
            crate::services::ProviderService::add_to_live_config(
                &ctx.state,
                app_type(&app)?,
                &id,
            )?;
            Ok(json!(true))
        }
        "switch_provider" => {
            let app = arg::<String>(&args, "app")?;
            let id = arg::<String>(&args, "id")?;
            let result =
                crate::services::ProviderService::switch(&ctx.state, app_type(&app)?, &id)?;
            ctx.events.publish(
                "provider-switched",
                json!({ "appType": app, "providerId": id }),
            );
            Ok(serde_json::to_value(result).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "update_providers_sort_order" => {
            let app = arg::<String>(&args, "app")?;
            let updates: Vec<crate::services::ProviderSortUpdate> = arg(&args, "updates")?;
            let changed = crate::services::ProviderService::update_sort_order(
                &ctx.state,
                app_type(&app)?,
                updates,
            )?;
            Ok(json!(changed))
        }
        "get_provider_editor_view" => {
            let app = arg::<String>(&args, "app")?;
            let app_type = app_type(&app)?;
            let settings_config = arg::<Value>(&args, "settingsConfig")?;
            let category = optional_arg::<String>(&args, "category")?;
            let provider_id = optional_arg::<String>(&args, "providerId")?;
            let meta = optional_arg::<ProviderMeta>(&args, "meta")?;
            let category = crate::services::ProviderService::editor_category(
                &ctx.state,
                &app_type,
                provider_id.as_deref(),
                category,
            )?;
            let view = crate::services::ProviderService::editor_view_with_meta(
                &ctx.state,
                app_type,
                &settings_config,
                category.as_deref(),
                provider_id.as_deref(),
                meta.as_ref(),
            )?;
            Ok(serde_json::to_value(view).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "import_default_config" => {
            let app = arg::<String>(&args, "app")?;
            let imported = crate::services::provider::import_default_config(
                &ctx.state,
                app_type(&app)?,
            )?;
            Ok(json!(imported))
        }
        "ensure_codex_official_provider" => {
            let created = ctx.state.db.ensure_official_seed_by_id(
                crate::database::CODEX_OFFICIAL_PROVIDER_ID,
                AppType::Codex,
            )?;
            Ok(json!(created))
        }
        "ensure_grokbuild_official_provider" => {
            let created = ctx.state.db.ensure_official_seed_by_id(
                crate::database::GROKBUILD_OFFICIAL_PROVIDER_ID,
                AppType::GrokBuild,
            )?;
            Ok(json!(created))
        }
        "ensure_claude_desktop_official_provider" => {
            let created = ctx.state.db.ensure_official_seed_by_id(
                crate::database::CLAUDE_DESKTOP_OFFICIAL_PROVIDER_ID,
                AppType::ClaudeDesktop,
            )?;
            Ok(json!(created))
        }
        "get_universal_provider" => {
            let id = arg::<String>(&args, "id")?;
            let provider = ctx.state.db.get_universal_provider(&id)?;
            Ok(serde_json::to_value(provider).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "upsert_universal_provider" => {
            let provider = arg::<UniversalProvider>(&args, "provider")?;
            let id = provider.id.clone();
            let changed =
                crate::services::ProviderService::upsert_universal(&ctx.state, provider)?;
            ctx.events.publish(
                "universal-provider-synced",
                json!({ "action": "upsert", "id": id }),
            );
            Ok(json!(changed))
        }
        "delete_universal_provider" => {
            let id = arg::<String>(&args, "id")?;
            let changed =
                crate::services::ProviderService::delete_universal(&ctx.state, &id)?;
            ctx.events.publish(
                "universal-provider-synced",
                json!({ "action": "delete", "id": id }),
            );
            Ok(json!(changed))
        }
        "sync_universal_provider" => {
            let id = arg::<String>(&args, "id")?;
            let changed =
                crate::services::ProviderService::sync_universal_to_apps(&ctx.state, &id)?;
            ctx.events.publish(
                "universal-provider-synced",
                json!({ "action": "sync", "id": id }),
            );
            Ok(json!(changed))
        }
        "get_custom_icons" => {
            let icons = icon::list_library_icons(&ctx.state.db)?;
            Ok(serde_json::to_value(icons).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "add_custom_icon" => {
            let name = arg::<String>(&args, "name")?;
            let data = arg::<String>(&args, "data")?;
            let result = icon::add_library_icon(&ctx.state.db, &name, &data)?;
            Ok(serde_json::to_value(result).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "rename_custom_icon" => {
            let id = arg::<String>(&args, "id")?;
            let name = arg::<String>(&args, "name")?;
            let entry = icon::rename_library_icon(&ctx.state.db, &id, &name)?;
            Ok(serde_json::to_value(entry).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "delete_custom_icon" => {
            let id = arg::<String>(&args, "id")?;
            icon::delete_library_icon(&ctx.state.db, &id)?;
            Ok(json!(true))
        }
        "list_profiles" => {
            let profiles = ProfileService::list(&ctx.state)?;
            let current_ids = CurrentProfileIds {
                claude: ctx
                    .state
                    .db
                    .get_current_profile_id(ProfileScope::Claude.as_str())?,
                claude_desktop: ctx
                    .state
                    .db
                    .get_current_profile_id(ProfileScope::ClaudeDesktop.as_str())?,
                codex: ctx
                    .state
                    .db
                    .get_current_profile_id(ProfileScope::Codex.as_str())?,
            };
            let response = ProfilesResponse {
                profiles: profiles.into_iter().map(ProfileDto::from).collect(),
                current_ids,
            };
            Ok(serde_json::to_value(response).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "create_profile" => {
            let name = arg::<String>(&args, "name")?;
            let scope = ProfileScope::parse(&arg::<String>(&args, "scope")?)
                .map_err(|e| RpcError::BadRequest(e.to_string()))?;
            let profile = ProfileService::create(&ctx.state, &name, scope)?;
            Ok(serde_json::to_value(ProfileDto::from(profile))
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "update_profile" => {
            let id = arg::<String>(&args, "id")?;
            let name = optional_arg::<String>(&args, "name")?;
            let resnapshot = args
                .get("resnapshot")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let scope = optional_arg::<String>(&args, "scope")?
                .map(|value| ProfileScope::parse(&value))
                .transpose()
                .map_err(|e| RpcError::BadRequest(e.to_string()))?;
            let profile = ProfileService::update(&ctx.state, &id, name, resnapshot, scope)?;
            Ok(serde_json::to_value(ProfileDto::from(profile))
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "delete_profile" => {
            let id = arg::<String>(&args, "id")?;
            ProfileService::delete(&ctx.state, &id)?;
            Ok(json!(null))
        }
        "clear_current_profile" => {
            let scope = ProfileScope::parse(&arg::<String>(&args, "scope")?)
                .map_err(|e| RpcError::BadRequest(e.to_string()))?;
            ctx.state.db.set_current_profile_id(scope.as_str(), None)?;
            Ok(json!(null))
        }
        "apply_profile" => {
            let id = arg::<String>(&args, "id")?;
            let scope = ProfileScope::parse(&arg::<String>(&args, "scope")?)
                .map_err(|e| RpcError::BadRequest(e.to_string()))?;
            let warnings = ProfileService::apply(&ctx.state, &id, scope)?;
            publish_profile_events(ctx, &id, scope);
            Ok(serde_json::to_value(warnings)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_global_proxy_url" => {
            Ok(json!(ctx.state.db.get_global_proxy_url()?))
        }
        "set_global_proxy_url" => {
            let url = arg::<String>(&args, "url")?;
            let url_opt = if url.trim().is_empty() {
                None
            } else {
                Some(url.as_str())
            };
            crate::proxy::http_client::validate_proxy(url_opt)
                .map_err(RpcError::BadRequest)?;
            ctx.state.db.set_global_proxy_url(url_opt)?;
            crate::proxy::http_client::apply_proxy(url_opt)
                .map_err(RpcError::Internal)?;
            Ok(json!(null))
        }
        "get_upstream_proxy_status" => {
            let url = crate::proxy::http_client::get_current_proxy_url();
            Ok(json!({ "enabled": url.is_some(), "proxyUrl": url }))
        }
        "check_env_conflicts" => {
            let app = arg::<String>(&args, "app")?;
            let conflicts = crate::services::env_checker::check_env_conflicts(&app)?;
            Ok(serde_json::to_value(conflicts).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "delete_env_vars" => {
            let conflicts: Vec<crate::services::env_checker::EnvConflict> =
                arg(&args, "conflicts")?;
            let info = crate::services::env_manager::delete_env_vars(conflicts)?;
            Ok(serde_json::to_value(info).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "restore_env_backup" => {
            // web-fork: 上游 v4.0.40 移除了 env_manager::restore_from_backup（备份只删不还原）。
            let backup_path = arg::<String>(&args, "backupPath")?;
            let path = std::path::PathBuf::from(&backup_path);
            let content = std::fs::read_to_string(&path)
                .map_err(|e| RpcError::Internal(format!("读取备份失败: {e}")))?;
            let backup: crate::services::env_manager::BackupInfo =
                serde_json::from_str(&content)
                    .map_err(|e| RpcError::Internal(format!("解析备份失败: {e}")))?;
            for conflict in &backup.conflicts {
                // 备份里存的是删除前的 var_value，重新写回对应来源。
                match conflict.source_type.as_str() {
                    "file" => {
                        let file_path = conflict
                            .source_path
                            .rsplit_once(':')
                            .map(|(p, _)| p)
                            .ok_or_else(|| {
                                RpcError::Internal("无效的备份来源路径".into())
                            })?;
                        let line = format!(
                            "export {}={}",
                            conflict.var_name, conflict.var_value
                        );
                        let mut lines: Vec<String> =
                            std::fs::read_to_string(file_path)
                                .map_err(|e| {
                                    RpcError::Internal(format!("读取文件失败: {e}"))
                                })?
                                .lines()
                                .map(String::from)
                                .collect();
                        if !lines.iter().any(|l| l.contains(&conflict.var_name)) {
                            lines.push(line);
                            std::fs::write(file_path, lines.join("\n"))
                                .map_err(|e| {
                                    RpcError::Internal(format!("写入文件失败: {e}"))
                                })?;
                        }
                    }
                    _ => {
                        // system 来源在 Unix 上无法写回进程环境，跳过。
                    }
                }
            }
            Ok(json!(null))
        }
        "get_claude_code_config_path" => Ok(json!(
            crate::config::get_claude_settings_path()
                .to_string_lossy()
                .to_string()
        )),
        "get_app_config_path" => Ok(json!(
            crate::config::get_app_config_path().to_string_lossy().to_string()
        )),
        "get_claude_config_status" => {
            let status = crate::config::get_claude_config_status();
            Ok(serde_json::to_value(status).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_config_dir" => {
            let app = arg::<String>(&args, "app")?;
            let dir = match app_type(&app)? {
                AppType::Claude => crate::config::get_claude_config_dir(),
                AppType::ClaudeDesktop => crate::claude_desktop_config::get_config_library_path()
                    .map_err(|e| RpcError::Internal(e.to_string()))?,
                AppType::Codex => crate::codex_config::get_codex_config_dir(),
                AppType::Gemini => crate::gemini_config::get_gemini_dir(),
                AppType::GrokBuild => crate::grok_config::get_grok_config_dir(),
                AppType::OpenCode => crate::opencode_config::get_opencode_dir(),
                AppType::OpenClaw => crate::openclaw_config::get_openclaw_dir(),
                AppType::Hermes => crate::hermes_config::get_hermes_dir(),
                AppType::Pi => crate::pi_config::get_pi_agent_dir()
                    .map_err(|e| RpcError::Internal(e.to_string()))?,
                AppType::Mcode => crate::mcode_config::config_path()
                    .parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_default(),
                AppType::Kimi => crate::kimi_config::data_dir(),
                AppType::Dsh => crate::dsh_config::data_dir(),
                AppType::Agy => crate::agy_config::agy_dir(),
                AppType::Omp => crate::omp_config::get_omp_agent_dir()
                    .map_err(|e| RpcError::Internal(e.to_string()))?,
                AppType::Copilot => crate::copilot_config::copilot_dir(),
                AppType::WorkBuddy => crate::workbuddy_config::data_dir(),
                // web-fork: new upstream apps; web manages them like other CLIs
                AppType::Codebuddy | AppType::ZCode => crate::config::get_claude_config_dir(),
                AppType::Qoder => {
                    crate::qoder_config::data_dir(crate::settings::QoderEdition::default())
                }
                AppType::StepCode => {
                    crate::stepcode_config::get_stepcode_config_root()
                        .map_err(|e| RpcError::Internal(e.to_string()))?
                }
            };
            Ok(json!(dir.to_string_lossy().to_string()))
        }
        "get_opencode_live_provider_ids" => {
            let providers = crate::opencode_config::get_providers()
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(providers.keys().cloned().collect::<Vec<_>>()))
        }
        "get_opencode_default_model" => Ok(json!(
            crate::opencode_config::get_default_model()
                .map_err(|e| RpcError::Internal(e.to_string()))?
        )),
        "set_opencode_default_model" => {
            let model = arg::<String>(&args, "model")?;
            crate::opencode_config::set_default_model(&model)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(null))
        }
        "get_claude_mcp_status" => {
            let servers = crate::claude_mcp::read_mcp_servers_map()?;
            Ok(json!({ "servers": servers }))
        }
        "read_claude_mcp_config" => Ok(json!(crate::claude_mcp::read_mcp_json()?)),
        "upsert_claude_mcp_server" => {
            let id = arg::<String>(&args, "id")?;
            let spec = arg::<Value>(&args, "spec")?;
            let mut servers = crate::claude_mcp::read_mcp_servers_map()?;
            servers.insert(id, spec);
            crate::claude_mcp::set_mcp_servers_map(&servers)?;
            Ok(json!(null))
        }
        "delete_claude_mcp_server" => {
            let id = arg::<String>(&args, "id")?;
            let mut servers = crate::claude_mcp::read_mcp_servers_map()?;
            servers.remove(&id);
            crate::claude_mcp::set_mcp_servers_map(&servers)?;
            Ok(json!(null))
        }
        "validate_mcp_command" => {
            let cmd = arg::<String>(&args, "cmd")?;
            let ok = std::env::var("PATH")
                .unwrap_or_default()
                .split(':')
                .any(|dir| {
                    !dir.is_empty()
                        && std::path::Path::new(dir).join(&cmd).is_file()
                });
            Ok(json!({
                "valid": ok,
                "command": cmd,
            }))
        }
        "get_mcp_config" => {
            let app = arg::<String>(&args, "app")?;
            let app_ty = app_type(&app)?;
            let all = McpService::get_all_servers(&ctx.state)?;
            let servers: Vec<&McpServer> = all
                .values()
                .filter(|server| server.apps.is_enabled_for(&app_ty))
                .collect();
            Ok(json!({
                "configPath": crate::config::get_app_config_path().to_string_lossy().to_string(),
                "servers": servers,
            }))
        }
        "upsert_mcp_server_in_config" => {
            let app = arg::<String>(&args, "app")?;
            let id = arg::<String>(&args, "id")?;
            let spec = arg::<Value>(&args, "spec")?;
            let sync_other_side = args
                .get("syncOtherSide")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let app_ty = app_type(&app)?;
            let existing = ctx.state.db.get_all_mcp_servers()?.get(&id).cloned();
            let mut server = if let Some(mut existing) = existing {
                existing.server = spec.clone();
                existing.apps.set_enabled_for(&app_ty, true);
                existing
            } else {
                let mut apps = crate::app_config::McpApps::default();
                apps.set_enabled_for(&app_ty, true);
                let name = spec
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(&id)
                    .to_string();
                McpServer {
                    id: id.clone(),
                    name,
                    server: spec,
                    apps,
                    description: None,
                    homepage: None,
                    docs: None,
                    tags: Vec::new(),
                }
            };
            if sync_other_side {
                server.apps.claude = true;
                server.apps.codex = true;
                server.apps.gemini = true;
                server.apps.opencode = true;
            }
            McpService::upsert_server(&ctx.state, server)?;
            Ok(json!(true))
        }
        "delete_mcp_server_in_config" => {
            let id = arg::<String>(&args, "id")?;
            Ok(json!(McpService::delete_server(&ctx.state, &id)?))
        }
        "set_mcp_enabled" => {
            let app = arg::<String>(&args, "app")?;
            let id = arg::<String>(&args, "id")?;
            let enabled = arg::<bool>(&args, "enabled")?;
            McpService::toggle_app_locked(&ctx.state, &id, app_type(&app)?, enabled).await?;
            Ok(json!(null))
        }
        "get_mcp_servers" => {
            let servers = McpService::get_all_servers(&ctx.state)?;
            Ok(serde_json::to_value(servers).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "upsert_mcp_server" => {
            let server = arg::<McpServer>(&args, "server")?;
            McpService::upsert_server(&ctx.state, server)?;
            Ok(json!(null))
        }
        "delete_mcp_server" => {
            let id = arg::<String>(&args, "id")?;
            Ok(json!(McpService::delete_server(&ctx.state, &id)?))
        }
        "toggle_mcp_app" => {
            let server_id = arg::<String>(&args, "serverId")?;
            let app = arg::<String>(&args, "app")?;
            let enabled = arg::<bool>(&args, "enabled")?;
            McpService::toggle_app(&ctx.state, &server_id, app_type(&app)?, enabled)?;
            Ok(json!(null))
        }
        "scan_unmanaged_mcp_servers" => Ok(serde_json::to_value(
            McpService::scan_unmanaged(&ctx.state)?,
        )
        .map_err(|e| RpcError::Internal(e.to_string()))?),
        "import_mcp_from_apps" => {
            Ok(json!(McpService::import_from_all_apps(&ctx.state)?))
        }
        "resync_mcp_to_apps" => {
            let apps: Option<Vec<String>> = optional_arg(&args, "apps")?;
            let targets = McpService::resync_targets(apps.as_deref())?;
            let mut outcomes = Vec::with_capacity(targets.len());
            for app in targets {
                let _guard = ctx.state.proxy_service.lock_switch_for_app(app.as_str()).await;
                outcomes.push(McpService::resync_app(&ctx.state, &app));
            }
            Ok(serde_json::to_value(outcomes)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_prompts" => {
            let app = arg::<String>(&args, "app")?;
            let prompts = PromptService::get_prompts(&ctx.state, app_type(&app)?)?;
            Ok(serde_json::to_value(prompts).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "upsert_prompt" => {
            let app = arg::<String>(&args, "app")?;
            let id = arg::<String>(&args, "id")?;
            let prompt = arg::<Prompt>(&args, "prompt")?;
            PromptService::upsert_prompt(&ctx.state, app_type(&app)?, &id, prompt)?;
            Ok(json!(null))
        }
        "delete_prompt" => {
            let app = arg::<String>(&args, "app")?;
            let id = arg::<String>(&args, "id")?;
            PromptService::delete_prompt(&ctx.state, app_type(&app)?, &id)?;
            Ok(json!(null))
        }
        "enable_prompt" => {
            let app = arg::<String>(&args, "app")?;
            let id = arg::<String>(&args, "id")?;
            PromptService::enable_prompt(&ctx.state, app_type(&app)?, &id)?;
            Ok(json!(null))
        }
        "get_current_prompt_file_content" => {
            let app = arg::<String>(&args, "app")?;
            Ok(json!(PromptService::get_current_file_content(app_type(&app)?)?))
        }
        "get_prompt_file_location" => {
            let app = arg::<String>(&args, "app")?;
            let path = crate::prompt_files::prompt_file_path(&app_type(&app)?)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!({
                "path": path.to_string_lossy().to_string(),
                "displayPath": crate::prompt_files::display_path(&path),
            }))
        }
        "get_pi_prompt_file" => {
            let kind = arg::<PiPromptFileKind>(&args, "kind")?;
            let snapshot = PiPromptFileService::read(kind)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(snapshot).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "replace_pi_prompt_file" => {
            let kind = arg::<PiPromptFileKind>(&args, "kind")?;
            let expected = arg::<String>(&args, "expectedRevision")?;
            let content = arg::<String>(&args, "content")?;
            let snapshot = PiPromptFileService::replace(kind, &expected, &content)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(snapshot).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "delete_pi_prompt_file" => {
            let kind = arg::<PiPromptFileKind>(&args, "kind")?;
            let expected = arg::<String>(&args, "expectedRevision")?;
            Ok(json!(PiPromptFileService::delete(kind, &expected)
                .map_err(|e| RpcError::Internal(e.to_string()))?))
        }
        "list_pi_prompt_templates" => {
            let templates = PiPromptTemplateService::list()
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(templates)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "upsert_pi_prompt_template" => {
            let slug = arg::<String>(&args, "slug")?;
            let original_slug = optional_arg::<String>(&args, "originalSlug")?;
            let expected = arg::<String>(&args, "expectedRevision")?;
            let content = arg::<String>(&args, "content")?;
            let template = PiPromptTemplateService::upsert(
                &slug,
                original_slug.as_deref(),
                &expected,
                &content,
            )
            .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(template)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "delete_pi_prompt_template" => {
            let slug = arg::<String>(&args, "slug")?;
            let expected = arg::<String>(&args, "expectedRevision")?;
            Ok(json!(PiPromptTemplateService::delete(&slug, &expected)
                .map_err(|e| RpcError::Internal(e.to_string()))?))
        }
        "get_installed_skills" => {
            let skills = SkillService::get_all_installed(&ctx.state.db)?;
            Ok(serde_json::to_value(skills).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_skill_backups" => {
            let backups = SkillService::list_backups()?;
            Ok(serde_json::to_value(backups).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "delete_skill_backup" => {
            let backup_id = arg::<String>(&args, "backupId")?;
            SkillService::delete_backup(&backup_id)?;
            Ok(json!(true))
        }
        "install_skill_unified" => {
            let skill = arg::<DiscoverableSkill>(&args, "skill")?;
            let current_app = arg::<String>(&args, "currentApp")?;
            let installed = ctx
                .skills
                .install(&ctx.state.db, &skill, &app_type(&current_app)?)
                .await?;
            Ok(serde_json::to_value(installed)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "uninstall_skill_unified" => {
            let id = arg::<String>(&args, "id")?;
            let result = SkillService::uninstall(&ctx.state.db, &id)?;
            Ok(serde_json::to_value(result).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "restore_skill_backup" => {
            let backup_id = arg::<String>(&args, "backupId")?;
            let current_app = arg::<String>(&args, "currentApp")?;
            let installed = SkillService::restore_from_backup(
                &ctx.state.db,
                &backup_id,
                &app_type(&current_app)?,
            )?;
            Ok(serde_json::to_value(installed)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "toggle_skill_app" => {
            let id = arg::<String>(&args, "id")?;
            let app = arg::<String>(&args, "app")?;
            let enabled = arg::<bool>(&args, "enabled")?;
            SkillService::toggle_app(&ctx.state.db, &id, &app_type(&app)?, enabled)?;
            Ok(json!(true))
        }
        "scan_unmanaged_skills" => {
            let skills = SkillService::scan_unmanaged(&ctx.state.db)?;
            Ok(serde_json::to_value(skills).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "import_skills_from_apps" => {
            let imports = arg::<Vec<ImportSkillSelection>>(&args, "imports")?;
            let skills = SkillService::import_from_apps(&ctx.state.db, imports)?;
            Ok(serde_json::to_value(skills).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "discover_available_skills" => {
            let repos = ctx.state.db.get_skill_repos()?;
            let force_refresh = args
                .get("forceRefresh")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let result = ctx
                .skills
                .discover_available_report(repos, force_refresh)
                .await?;
            Ok(serde_json::to_value(result)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "check_skill_updates" => {
            let ids = optional_arg::<Vec<String>>(&args, "ids")?;
            let result = ctx
                .skills
                .check_updates_report(&ctx.state.db, ids.as_deref())
                .await?;
            Ok(serde_json::to_value(result)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "resync_skills_to_apps" => {
            let db = ctx.state.db.clone();
            let outcomes: Vec<crate::services::skill::SkillAppSyncOutcome> =
                tokio::task::spawn_blocking(move || SkillService::resync_all_apps(&db))
                    .await
                    .map_err(|e| RpcError::Internal(format!("重新同步 Skill 失败: {e}")))?;
            Ok(serde_json::to_value(outcomes)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "update_skill" => {
            let id = arg::<String>(&args, "id")?;
            let installed = ctx.skills.update_skill(&ctx.state.db, &id).await?;
            Ok(serde_json::to_value(installed)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "migrate_skill_storage" => {
            let target = arg::<SkillStorageLocation>(&args, "target")?;
            let result = SkillService::migrate_storage(&ctx.state.db, target)?;
            Ok(serde_json::to_value(result).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_cc_switch_skills_dir" => Ok(json!(
            ctx.config_dir.join("skills").to_string_lossy().to_string()
        )),
        "search_skills_sh" => {
            let query = arg::<String>(&args, "query")?;
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
            let result = SkillService::search_skills_sh(&query, limit).await?;
            Ok(serde_json::to_value(result)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_missing_skills" => {
            let ids = SkillService::list_missing(&ctx.state.db)?;
            Ok(serde_json::to_value(ids).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "remove_missing_skills" => {
            let ids = arg::<Vec<String>>(&args, "ids")?;
            let removed = SkillService::remove_missing(&ctx.state.db, &ids)?;
            Ok(serde_json::to_value(removed).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_skills" | "get_skills_for_app" => {
            let skills = SkillService::get_all_installed(&ctx.state.db)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(skills).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "install_skill" | "install_skill_for_app" => {
            let directory = arg::<String>(&args, "directory")?;
            let app = optional_arg::<String>(&args, "app")?
                .unwrap_or_else(|| "claude".to_string());
            let app_ty = app_type(&app)?;
            let repos = ctx.state.db.get_skill_repos()?;
            let skills = ctx.skills.discover_available(repos).await?;
            let skill = skills
                .into_iter()
                .find(|skill| {
                    let install_name = std::path::Path::new(&skill.directory)
                        .file_name()
                        .map(|name| name.to_string_lossy().to_string())
                        .unwrap_or_else(|| skill.directory.clone());
                    install_name.eq_ignore_ascii_case(&directory)
                        || skill.directory.eq_ignore_ascii_case(&directory)
                })
                .ok_or_else(|| {
                    RpcError::BadRequest(format!("未找到可安装的 Skill: {directory}"))
                })?;
            ctx.skills.install(&ctx.state.db, &skill, &app_ty).await?;
            Ok(json!(true))
        }
        // ---- v4.0.40 新增前端命令的 Web 端实现 ----
        "get_unreadable_providers" => {
            let app = arg::<String>(&args, "app")?;
            let app_ty = app_type(&app)?;
            let entries =
                crate::services::ProviderService::list_unreadable(&ctx.state, app_ty)
                    .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(entries)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_unreadable_mcp_servers" => {
            let servers = McpService::list_unreadable(&ctx.state)?;
            Ok(serde_json::to_value(servers)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "start_mcp_connectivity_checks" => {
            // web-fork: 桌面端经 Tauri Channel 逐条回推连通性结果；Web 端没有
            // 每连接 channel，检查结果无法回传，返回空批次让前端按「无结果」降级。
            Ok(json!(null))
        }
        "cancel_mcp_connectivity_checks" => {
            let _batch_id = arg::<String>(&args, "batchId")?;
            Ok(json!(null))
        }
        "search_session_content" => {
            let query = arg::<String>(&args, "query")?;
            let provider_ids = optional_arg::<Vec<String>>(&args, "providerIds")?;
            let limit = optional_arg::<usize>(&args, "limit")?;
            let request_id = optional_arg::<String>(&args, "requestId")?;
            let request = crate::session_manager::search::begin_search(request_id.unwrap_or_else(
                || uuid_v4(),
            ));
            let result = tokio::task::spawn_blocking(move || {
                crate::session_manager::search::search(
                    &query,
                    provider_ids,
                    limit.unwrap_or(crate::session_manager::search::DEFAULT_LIMIT),
                    request,
                )
            })
            .await
            .map_err(|e| RpcError::Internal(format!("搜索会话正文失败: {e}")))??;
            Ok(serde_json::to_value(result)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "cancel_session_content_search" => {
            let request_id = arg::<String>(&args, "requestId")?;
            crate::session_manager::search::cancel_search(&request_id);
            Ok(json!(null))
        }
        "sync_session_index" => {
            // web-fork: 桌面端经 AppHandle 推 session-index-status 事件；Web 端
            // 用事件总线发布同样的状态。
            let events = ctx.events.clone();
            let status = crate::session_manager::search::start_sync(move |status| {
                if let Ok(payload) = serde_json::to_value(&status) {
                    events.publish("session-index-status", payload);
                }
            });
            Ok(serde_json::to_value(status)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "clear_session_index" => {
            tokio::task::spawn_blocking(crate::session_manager::search::clear)
                .await
                .map_err(|e| RpcError::Internal(format!("清除索引失败: {e}")))?
                .map_err(RpcError::Internal)?;
            Ok(json!(true))
        }
        "get_config_status" => {
            let app = arg::<String>(&args, "app")?;
            let workbuddy_edition: Option<crate::workbuddy_config::WorkBuddyEdition> =
                optional_arg(&args, "workbuddyEdition")?;
            let status = match app_type(&app)? {
                AppType::Claude => {
                    let s = crate::config::get_claude_config_status();
                    (s.exists, s.path.clone())
                }
                AppType::ClaudeDesktop => {
                    let status = crate::claude_desktop_config::get_status(
                        ctx.state.db.as_ref(),
                        ctx.state.proxy_service.is_running().await,
                    )?;
                    (
                        status.configured,
                        status.config_library_path.unwrap_or_default(),
                    )
                }
                AppType::Codex => {
                    let auth_path = crate::codex_config::get_codex_auth_path();
                    let config_text =
                        crate::codex_config::read_codex_config_text().unwrap_or_default();
                    (
                        auth_path.exists() || !config_text.trim().is_empty(),
                        crate::codex_config::get_codex_config_dir()
                            .to_string_lossy()
                            .into_owned(),
                    )
                }
                AppType::WorkBuddy => {
                    let dir = workbuddy_edition
                        .map(crate::workbuddy_config::data_dir_for)
                        .unwrap_or_else(crate::workbuddy_config::data_dir);
                    let exists = dir.join("models.json").exists()
                        || crate::workbuddy_config::dir_has_workbuddy_data(&dir);
                    (exists, dir.to_string_lossy().into_owned())
                }
                app_ty => {
                    let dir = app_config_dir_for(app_ty);
                    (dir.exists(), dir.to_string_lossy().into_owned())
                }
            };
            Ok(json!({
                "exists": status.0,
                "path": status.1,
            }))
        }
        "refresh_local_skill_metadata" => {
            let db = ctx.state.db.clone();
            let updated = tokio::task::spawn_blocking(move || {
                SkillService::refresh_local_skill_metadata(&db)
                    .map_err(|e| e.to_string())
            })
            .await
            .map_err(|e| RpcError::Internal(format!("刷新 Skill 元数据失败: {e}")))?
            .map_err(RpcError::Internal)?;
            Ok(json!(updated))
        }
        "get_skill_repo_tokens" => {
            let skills = ctx.skills.clone();
            let list = tokio::task::spawn_blocking(move || skills.repo_token_list())
                .await
                .map_err(|e| RpcError::Internal(format!("读取令牌失败: {e}")))?
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(list)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "set_skill_repo_token" => {
            let host = arg::<String>(&args, "host")?;
            let token = arg::<String>(&args, "token")?;
            let skills = ctx.skills.clone();
            let normalized = tokio::task::spawn_blocking(move || {
                skills.set_repo_token(&host, &token).map_err(|e| e.to_string())
            })
            .await
            .map_err(|e| RpcError::Internal(format!("保存令牌失败: {e}")))?
            .map_err(RpcError::Internal)?;
            Ok(json!(normalized))
        }
        "delete_skill_repo_token" => {
            let host = arg::<String>(&args, "host")?;
            let skills = ctx.skills.clone();
            let normalized = tokio::task::spawn_blocking(move || {
                skills.delete_repo_token(&host).map_err(|e| e.to_string())
            })
            .await
            .map_err(|e| RpcError::Internal(format!("删除令牌失败: {e}")))?
            .map_err(RpcError::Internal)?;
            Ok(json!(normalized))
        }
        "get_privacy_filter_config" => {
            let mut config = ctx.state.db.get_privacy_filter_config()?;
            crate::proxy::privacy_filter::normalize_config(&mut config);
            Ok(serde_json::to_value(config)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "set_privacy_filter_config" => {
            let mut config = arg::<crate::proxy::types::PrivacyFilterConfig>(&args, "config")?;
            crate::proxy::privacy_filter::normalize_config(&mut config);
            let errors = crate::proxy::privacy_filter::validate_config(&config);
            if let Some(first) = errors.first() {
                return Err(RpcError::BadRequest(format!(
                    "{}: {}",
                    first.rule_id, first.message
                )));
            }
            ctx.state
                .db
                .set_privacy_filter_config(&config)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            if config.enabled {
                std::thread::spawn(move || {
                    crate::proxy::privacy_filter::warm_up_with_config(config);
                });
            }
            Ok(json!(true))
        }
        "get_privacy_filter_builtin_rules" => {
            let rules = tokio::task::spawn_blocking(crate::proxy::privacy_filter::builtin_rules)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(rules)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "preview_privacy_filter" => {
            let config = arg::<crate::proxy::types::PrivacyFilterConfig>(&args, "config")?;
            let sample_text = arg::<String>(&args, "sampleText")?;
            let language = optional_arg::<String>(&args, "language")?;
            let result = tokio::task::spawn_blocking(move || {
                let lang = language.unwrap_or_else(crate::tray::tray_language);
                let placeholders =
                    crate::proxy::privacy_filter::Placeholders::for_language(&lang);
                crate::proxy::privacy_filter::preview(&config, &sample_text, placeholders)
            })
            .await
            .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(result)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "fetch_exchange_rates" => {
            let rates = crate::services::exchange_rates::fetch_usd_rates()
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(rates)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "fetch_models_dev" => {
            let body = crate::services::model_pricing::fetch_models_dev()
                .await
                .map_err(RpcError::Internal)?;
            Ok(json!(body))
        }
        "fetch_modelinfo_dev" => {
            let payload = crate::services::model_pricing::fetch_modelinfo_dev()
                .await
                .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(payload).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "diagnose_ip" => {
            let url = arg::<String>(&args, "url")?;
            let report = crate::services::ip_diagnostics::diagnose(&url)
                .await
                .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(report)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_auto_update_status" => {
            // web-fork: Web 部署无桌面自动更新通道，恒报「不支持自动安装」。
            Ok(json!({
                "supported": false,
                "enabled": false,
                "downloading": false,
                "ready": null,
                "routingInUse": false,
            }))
        }
        "download_app_update" => Ok(json!(null)),
        // ---- 插件管理（services::plugin_manager 是纯库函数，直接复用）----
        "list_installed_plugins" => {
            let app = arg::<crate::services::plugin_manager::PluginApp>(&args, "app")?;
            let outcome = tokio::task::spawn_blocking(move || {
                crate::services::plugin_manager::list_installed(app)
            })
            .await
            .map_err(|e| RpcError::Internal(format!("插件任务失败: {e}")))?
            .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(outcome)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "list_plugin_catalog" => {
            let app = arg::<crate::services::plugin_manager::PluginApp>(&args, "app")?;
            let outcome = tokio::task::spawn_blocking(move || {
                crate::services::plugin_manager::list_catalog(app)
            })
            .await
            .map_err(|e| RpcError::Internal(format!("插件任务失败: {e}")))?
            .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(outcome)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "list_plugin_marketplaces" => {
            let app = arg::<crate::services::plugin_manager::PluginApp>(&args, "app")?;
            let outcome = tokio::task::spawn_blocking(move || {
                crate::services::plugin_manager::list_marketplaces(app)
            })
            .await
            .map_err(|e| RpcError::Internal(format!("插件任务失败: {e}")))?
            .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(outcome)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "install_plugin" => {
            let app = arg::<crate::services::plugin_manager::PluginApp>(&args, "app")?;
            let id = arg::<String>(&args, "id")?;
            let outcome = tokio::task::spawn_blocking(move || {
                crate::services::plugin_manager::install_plugin(app, &id)
            })
            .await
            .map_err(|e| RpcError::Internal(format!("插件任务失败: {e}")))?
            .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(outcome)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "uninstall_plugin" => {
            let app = arg::<crate::services::plugin_manager::PluginApp>(&args, "app")?;
            let id = arg::<String>(&args, "id")?;
            let db = ctx.state.db.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                crate::services::plugin_manager::uninstall_plugin(&db, app, &id)
            })
            .await
            .map_err(|e| RpcError::Internal(format!("插件任务失败: {e}")))?
            .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(outcome)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "update_plugin" => {
            let app = arg::<crate::services::plugin_manager::PluginApp>(&args, "app")?;
            let id = arg::<String>(&args, "id")?;
            let db = ctx.state.db.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                crate::services::plugin_manager::update_plugin(&db, app, &id)
            })
            .await
            .map_err(|e| RpcError::Internal(format!("插件任务失败: {e}")))?
            .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(outcome)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "set_plugin_enabled" => {
            let app = arg::<crate::services::plugin_manager::PluginApp>(&args, "app")?;
            let id = arg::<String>(&args, "id")?;
            let enabled = arg::<bool>(&args, "enabled")?;
            let db = ctx.state.db.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                crate::services::plugin_manager::set_plugin_enabled(&db, app, &id, enabled)
            })
            .await
            .map_err(|e| RpcError::Internal(format!("插件任务失败: {e}")))?
            .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(outcome)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "add_plugin_marketplace" => {
            let app = arg::<crate::services::plugin_manager::PluginApp>(&args, "app")?;
            let source = arg::<String>(&args, "source")?;
            let outcome = tokio::task::spawn_blocking(move || {
                crate::services::plugin_manager::add_marketplace(app, &source)
            })
            .await
            .map_err(|e| RpcError::Internal(format!("插件任务失败: {e}")))?
            .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(outcome)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "remove_plugin_marketplace" => {
            let app = arg::<crate::services::plugin_manager::PluginApp>(&args, "app")?;
            let name = arg::<String>(&args, "name")?;
            let outcome = tokio::task::spawn_blocking(move || {
                crate::services::plugin_manager::remove_marketplace(app, &name)
            })
            .await
            .map_err(|e| RpcError::Internal(format!("插件任务失败: {e}")))?
            .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(outcome)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "refresh_plugin_marketplaces" => {
            let app = arg::<crate::services::plugin_manager::PluginApp>(&args, "app")?;
            let outcome = tokio::task::spawn_blocking(move || {
                crate::services::plugin_manager::refresh_marketplaces(app)
            })
            .await
            .map_err(|e| RpcError::Internal(format!("插件任务失败: {e}")))?
            .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(outcome)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "s3_sync_clear_settings" => {
            crate::settings::set_s3_sync_settings(None)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!({ "success": true }))
        }
        "copilot_cli_signed_in_account" => {
            let Some((login, github_domain)) = copilot_cli_login() else {
                return Ok(json!(null));
            };
            let accounts = ctx.copilot.read().await.list_accounts().await;
            let account_id = accounts
                .iter()
                .find(|account| {
                    account.login.eq_ignore_ascii_case(&login)
                        && account.github_domain.eq_ignore_ascii_case(&github_domain)
                })
                .map(|account| account.id.clone());
            Ok(json!({
                "login": login,
                "githubDomain": github_domain,
                "accountId": account_id,
            }))
        }
        // ---- WorkBuddy 官方账号 ----
        "workbuddy_model_owners" => {
            let owners = tokio::task::spawn_blocking(crate::workbuddy_config::model_owners)
                .await
                .map_err(|e| RpcError::Internal(format!("读取 models.json 失败: {e}")))?
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(owners)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "workbuddy_account_live_state" => {
            let manager = workbuddy_manager();
            let state = tokio::task::spawn_blocking(move || {
                manager.live_state_for(crate::workbuddy_config::current_edition())
            })
            .await
            .map_err(|e| RpcError::Internal(format!("读取 WorkBuddy 状态失败: {e}")))?;
            Ok(serde_json::to_value(state)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "workbuddy_account_import_current" => {
            let edition: Option<crate::workbuddy_config::WorkBuddyEdition> =
                optional_arg(&args, "edition")?;
            let edition = edition.unwrap_or_else(crate::workbuddy_config::current_edition);
            let manager = workbuddy_manager();
            let result = tokio::task::spawn_blocking(move || {
                let outcome = manager.import_current_edition(edition)?;
                let current = manager.status_for(edition)?.current_account_id;
                Ok(crate::web::rpc::WorkBuddyImportPayload {
                    account: crate::commands::map_workbuddy_account(
                        outcome.account,
                        current.as_deref(),
                    ),
                    created: outcome.created,
                })
            })
            .await
            .map_err(|e| RpcError::Internal(format!("收录 WorkBuddy 账号失败: {e}")))?
            .map_err(|e: crate::error::AppError| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(result)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "workbuddy_account_prepare_new_login" => {
            let reauth_account_id = optional_arg::<String>(&args, "reauthAccountId")?;
            let edition: Option<crate::workbuddy_config::WorkBuddyEdition> =
                optional_arg(&args, "edition")?;
            let edition = edition.unwrap_or_else(crate::workbuddy_config::current_edition);
            let manager = workbuddy_manager();
            let captured = tokio::task::spawn_blocking(move || {
                match reauth_account_id.as_deref() {
                    Some(account_id) => manager.prepare_reauth(account_id),
                    None => manager.prepare_new_login_edition(edition),
                }
            })
            .await
            .map_err(|e| RpcError::Internal(format!("准备登录失败: {e}")))?
            .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(captured.map(|account| {
                crate::commands::map_workbuddy_account(account, None)
            })))
        }
        "workbuddy_account_open_app" => {
            // web-fork: 上游 open_workbuddy 是命令私有实现且依赖桌面环境；
            // 服务器通常无桌面环境，返回降级错误让前端提示用户本机打开。
            Err(RpcError::Unsupported(
                "workbuddy_account_open_app".to_string(),
            ))
        }
        "workbuddy_account_quota" => {
            let account_id = arg::<String>(&args, "accountId")?;
            let force = optional_arg::<bool>(&args, "force")?.unwrap_or(false);
            let manager = workbuddy_manager();
            let quota = crate::services::workbuddy_account::account_quota(
                manager,
                account_id,
                force,
            )
            .await
            .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(quota)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "uninstall_skill" | "uninstall_skill_for_app" => {
            let directory = arg::<String>(&args, "directory")?;
            let skills = SkillService::get_all_installed(&ctx.state.db)?;
            let skill = skills
                .into_iter()
                .find(|skill| skill.directory.eq_ignore_ascii_case(&directory))
                .ok_or_else(|| {
                    RpcError::BadRequest(format!("未找到已安装的 Skill: {directory}"))
                })?;
            let result = SkillService::uninstall(&ctx.state.db, &skill.id)?;
            Ok(serde_json::to_value(result).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_skill_repos" => {
            let repos = ctx.state.db.get_skill_repos()?;
            Ok(serde_json::to_value(repos).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "add_skill_repo" => {
            let repo = arg::<SkillRepo>(&args, "repo")?;
            SkillService::validate_repo_ref(&repo.owner, &repo.name, &repo.branch)?;
            ctx.state.db.save_skill_repo(&repo)?;
            Ok(json!(true))
        }
        "remove_skill_repo" => {
            let owner = arg::<String>(&args, "owner")?;
            let name = arg::<String>(&args, "name")?;
            ctx.state.db.delete_skill_repo(&owner, &name)?;
            Ok(json!(true))
        }
        "install_skills_from_zip" => {
            let file_path = arg::<String>(&args, "filePath")?;
            let current_app = arg::<String>(&args, "currentApp")?;
            let result = SkillService::install_from_zip(
                &ctx.state.db,
                std::path::Path::new(&file_path),
                &app_type(&current_app)?,
            )?;
            Ok(serde_json::to_value(result)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_usage_summary" => {
            let summary = ctx.state.db.get_usage_summary(
                optional_arg::<i64>(&args, "startDate")?,
                optional_arg::<i64>(&args, "endDate")?,
                optional_arg::<String>(&args, "appType")?.as_deref(),
                optional_arg::<String>(&args, "providerName")?.as_deref(),
                optional_arg::<String>(&args, "model")?.as_deref(),
            )?;
            Ok(serde_json::to_value(summary)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_session_usage_summary" => {
            let app_type = arg::<String>(&args, "appType")?;
            let session_id = arg::<String>(&args, "sessionId")?;
            let summary = ctx.state.db.get_session_usage_summary(&app_type, &session_id)?;
            Ok(serde_json::to_value(summary)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_usage_summary_by_app" => {
            let rows = ctx.state.db.get_usage_summary_by_app(
                optional_arg::<i64>(&args, "startDate")?,
                optional_arg::<i64>(&args, "endDate")?,
                optional_arg::<String>(&args, "providerName")?.as_deref(),
                optional_arg::<String>(&args, "model")?.as_deref(),
            )?;
            Ok(serde_json::to_value(rows)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_usage_trends" => {
            let rows = ctx.state.db.get_daily_trends(
                optional_arg::<i64>(&args, "startDate")?,
                optional_arg::<i64>(&args, "endDate")?,
                optional_arg::<String>(&args, "appType")?.as_deref(),
                optional_arg::<String>(&args, "providerName")?.as_deref(),
                optional_arg::<String>(&args, "model")?.as_deref(),
            )?;
            Ok(serde_json::to_value(rows)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_usage_first_date" => {
            let date = ctx.state.db.get_first_usage_date(
                optional_arg::<String>(&args, "appType")?.as_deref(),
                optional_arg::<String>(&args, "providerName")?.as_deref(),
                optional_arg::<String>(&args, "model")?.as_deref(),
            )?;
            Ok(json!(date))
        }
        "get_provider_stats" => {
            let rows = ctx.state.db.get_provider_stats(
                optional_arg::<i64>(&args, "startDate")?,
                optional_arg::<i64>(&args, "endDate")?,
                optional_arg::<String>(&args, "appType")?.as_deref(),
                optional_arg::<String>(&args, "providerName")?.as_deref(),
                optional_arg::<String>(&args, "model")?.as_deref(),
            )?;
            Ok(serde_json::to_value(rows)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_model_stats" => {
            let rows = ctx.state.db.get_model_stats(
                optional_arg::<i64>(&args, "startDate")?,
                optional_arg::<i64>(&args, "endDate")?,
                optional_arg::<String>(&args, "appType")?.as_deref(),
                optional_arg::<String>(&args, "providerName")?.as_deref(),
                optional_arg::<String>(&args, "model")?.as_deref(),
            )?;
            Ok(serde_json::to_value(rows)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_request_logs" => {
            let filters = arg::<LogFilters>(&args, "filters")?;
            let page = args.get("page").and_then(Value::as_u64).unwrap_or(0) as u32;
            let page_size = args
                .get("pageSize")
                .and_then(Value::as_u64)
                .unwrap_or(20) as u32;
            let logs = ctx.state.db.get_request_logs(&filters, page, page_size)?;
            Ok(serde_json::to_value(logs)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_request_detail" => {
            let request_id = arg::<String>(&args, "requestId")?;
            let detail = ctx.state.db.get_request_detail(&request_id)?;
            Ok(serde_json::to_value(detail)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_model_pricing" => {
            ctx.state.db.ensure_model_pricing_seeded()?;
            crate::services::model_pricing::sync_local_model_pricing(&ctx.state.db)?;
            let conn = crate::database::lock_conn!(ctx.state.db.conn);
            let mut stmt = conn.prepare(
                "SELECT model_id, display_name, input_cost_per_million, output_cost_per_million,
                        cache_read_cost_per_million, cache_creation_cost_per_million
                 FROM model_pricing ORDER BY display_name",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(ModelPricingInfo {
                    model_id: row.get(0)?,
                    display_name: row.get(1)?,
                    input_cost_per_million: row.get(2)?,
                    output_cost_per_million: row.get(3)?,
                    cache_read_cost_per_million: row.get(4)?,
                    cache_creation_cost_per_million: row.get(5)?,
                })
            })?;
            let mut pricing = Vec::new();
            for row in rows {
                pricing.push(row?);
            }
            Ok(serde_json::to_value(pricing)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "update_model_pricing" => {
            crate::services::model_pricing::update_model_pricing(
                &ctx.state.db,
                ModelPricingInfo {
                    model_id: arg::<String>(&args, "modelId")?,
                    display_name: arg::<String>(&args, "displayName")?,
                    input_cost_per_million: arg::<String>(&args, "inputCost")?,
                    output_cost_per_million: arg::<String>(&args, "outputCost")?,
                    cache_read_cost_per_million: arg::<String>(&args, "cacheReadCost")?,
                    cache_creation_cost_per_million: arg::<String>(&args, "cacheCreationCost")?,
                },
            )?;
            Ok(json!(null))
        }
        "get_models_dev_sync_config" => {
            let state = crate::services::model_pricing::get_models_dev_sync_state(&ctx.state.db)?;
            Ok(serde_json::to_value(state)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "save_models_dev_sync_config" => {
            let config = arg::<crate::services::model_pricing::ModelsDevSyncConfig>(
                &args, "config",
            )?;
            crate::services::model_pricing::save_models_dev_sync_config(&ctx.state.db, config)?;
            Ok(json!(null))
        }
        "record_models_dev_sync_result" => {
            let expected_source: crate::services::model_pricing::ModelCatalogSource =
                arg(&args, "expectedSource")?;
            let force: bool = arg(&args, "force")?;
            let result: crate::services::model_pricing::ModelsDevSyncResult =
                arg(&args, "result")?;
            let changed = crate::services::model_pricing::record_models_dev_sync_result(
                &ctx.state.db,
                expected_source,
                force,
                result,
            )?;
            Ok(json!(changed))
        }
        "check_provider_limits" => {
            // web-fork: 上游 v4.0.40 移除了数据库层的 check_provider_limits，
            // Web 端无桌面限流服务可查，返回"未受限"的占位状态，前端降级展示。
            let _provider_id = arg::<String>(&args, "providerId")?;
            let _app_type = arg::<String>(&args, "appType")?;
            Ok(json!({
                "error": "removed in v4.0.40",
            }))
        }
        "delete_model_pricing" => {
            let model_id = arg::<String>(&args, "modelId")?;
            crate::services::model_pricing::delete_model_pricing(&ctx.state.db, &model_id)?;
            Ok(json!(null))
        }
        "sync_session_usage" => {
            let db = ctx.state.db.clone();
            let _guard = crate::services::session_usage::session_sync_mutex().lock().await;
            let result = tokio::task::spawn_blocking(move || {
                crate::services::session_usage::sync_all_unlocked(&db)
            })
            .await
            .map_err(|e| RpcError::Internal(format!("会话用量同步任务失败: {e}")))?;
            ctx.events.publish("usage-log-recorded", json!({}));
            Ok(serde_json::to_value(result)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_session_usage_last_sync" => Ok(json!(
            crate::services::session_usage::last_sync_completed_at()
        )),
        "rebuild_codex_usage" => {
            let db = ctx.state.db.clone();
            let _guard = crate::services::session_usage::session_sync_mutex().lock().await;
            let result = tokio::task::spawn_blocking(
                move || -> Result<_, crate::error::AppError> {
                    db.backup_database_file()?;
                    db.reset_codex_usage()?;
                    crate::services::session_usage_codex::sync_codex_usage(&db)
                },
            )
            .await
            .map_err(|e| RpcError::Internal(format!("Codex 用量重建任务失败: {e}")))??;
            crate::usage_events::notify_log_recorded();
            ctx.events.publish("usage-log-recorded", json!({}));
            Ok(serde_json::to_value(result)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_usage_data_sources" => {
            // web-fork: 上游 v4.0.40 移除了 get_data_source_breakdown，返回空清单降级。
            Ok(json!([] as [&str; 0]))
        }
        "start_proxy_server" => Ok(serde_json::to_value(
            ctx.state
                .proxy_service
                .start()
                .await
                .map_err(RpcError::Internal)?,
        )
        .map_err(|e| RpcError::Internal(e.to_string()))?),
        "stop_proxy_server" => {
            let takeover = ctx
                .state
                .proxy_service
                .get_takeover_status()
                .await
                .map_err(RpcError::Internal)?;
            if takeover.claude
                || takeover.codex
                || takeover.gemini
                || takeover.grokbuild
                || takeover.claude_desktop
            {
                return Err(RpcError::BadRequest(
                    "仍有应用处于代理接管状态，请先关闭对应应用接管后再停止本地路由。".into(),
                ));
            }
            ctx.state
                .proxy_service
                .stop()
                .await
                .map_err(RpcError::Internal)?;
            Ok(json!(null))
        }
        "stop_proxy_with_restore" => {
            crate::mode::controller::exit_all(&ctx.state)
                .await
                .map_err(RpcError::Internal)?;
            Ok(json!(null))
        }
        "get_proxy_takeover_status" => Ok(serde_json::to_value(
            ctx.state
                .proxy_service
                .get_takeover_status()
                .await
                .map_err(RpcError::Internal)?,
        )
        .map_err(|e| RpcError::Internal(e.to_string()))?),
        "set_proxy_takeover_for_app" => {
            let app_str = arg::<String>(&args, "appType")?;
            let enabled = arg::<bool>(&args, "enabled")?;
            let stack = optional_arg::<bool>(&args, "stack")?.unwrap_or(false);
            let route = optional_arg::<String>(&args, "route")?;
            let app = require_mode_app(&app_str)?;
            if enabled {
                crate::mode::controller::enter_with_route(
                    &ctx.state,
                    &app,
                    stack,
                    route.as_deref(),
                )
                .await
                .map_err(RpcError::Internal)?;
            } else {
                crate::mode::controller::exit(&ctx.state, &app)
                    .await
                    .map_err(RpcError::Internal)?;
            }
            Ok(json!(null))
        }
        "get_app_mode" => {
            let app_str = arg::<String>(&args, "appType")?;
            let app = require_mode_app(&app_str)?;
            let view = crate::mode::controller::app_mode_view(&ctx.state, &app)
                .map_err(RpcError::BadRequest)?;
            Ok(serde_json::to_value(view)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "set_proxy_route" => {
            let app_str = arg::<String>(&args, "appType")?;
            let provider_id = arg::<String>(&args, "providerId")?;
            let app = require_mode_app(&app_str)?;
            let result = crate::mode::controller::set_route(
                &ctx.state,
                &app,
                &provider_id,
            )
            .await
            .map_err(RpcError::Internal)?;
            ctx.events.publish(
                "provider-switched",
                json!({ "appType": app_str, "providerId": provider_id }),
            );
            Ok(serde_json::to_value(result)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "take_startup_attach_failures" => Ok(serde_json::to_value(
            crate::mode::controller::take_startup_attach_failures(),
        )
        .map_err(|e| RpcError::Internal(e.to_string()))?),
        "exit_proxy_apps_in_mode" => {
            let stack = arg::<bool>(&args, "stack")?;
            let apps = crate::mode::controller::exit_apps_in_mode(&ctx.state, stack)
                .await
                .map_err(RpcError::Internal)?;
            Ok(json!(apps))
        }
        "get_direct_provider" => {
            let app_str = arg::<String>(&args, "appType")?;
            let app = require_mode_app(&app_str)?;
            let provider = crate::mode::controller::direct_provider_id(&ctx.state, &app)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(provider))
        }
        "get_proxy_stack" => {
            let app_str = arg::<String>(&args, "appType")?;
            let app = require_mode_app(&app_str)?;
            let view = crate::mode::controller::stack_view_with_clients(&ctx.state, &app)
                .await
                .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(view)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_proxy_status" => Ok(serde_json::to_value(
            ctx.state
                .proxy_service
                .get_status()
                .await
                .map_err(RpcError::Internal)?,
        )
        .map_err(|e| RpcError::Internal(e.to_string()))?),
        "get_proxy_config" => {
            let config = ctx.state.db.get_global_proxy_config().await?;
            Ok(json!({
                "listen_address": config.listen_address,
                "listen_port": config.listen_port,
                "enable_logging": config.enable_logging,
            }))
        }
        "update_proxy_config" => {
            let listen_address = arg::<String>(&args, "listen_address")
                .or_else(|_| arg::<String>(&args, "listenAddress"))?;
            let listen_port = arg::<u16>(&args, "listen_port")
                .or_else(|_| arg::<u16>(&args, "listenPort"))?;
            let enable_logging = arg::<bool>(&args, "enable_logging")
                .or_else(|_| arg::<bool>(&args, "enableLogging"))?;
            let mut config = ctx.state.db.get_global_proxy_config().await?;
            config.listen_address = listen_address;
            config.listen_port = listen_port;
            config.enable_logging = enable_logging;
            ctx.state
                .db
                .update_global_proxy_config(config)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            crate::mode::controller::resync_routes(&ctx.state)
                .await
                .map_err(RpcError::Internal)?;
            Ok(json!(null))
        }
        "get_global_proxy_config" => Ok(serde_json::to_value(
            ctx.state
                .db
                .get_global_proxy_config()
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?,
        )
        .map_err(|e| RpcError::Internal(e.to_string()))?),
        "update_global_proxy_config" => {
            let config = arg::<crate::proxy::types::GlobalProxyConfig>(&args, "config")?;
            let restarted = ctx
                .state
                .proxy_service
                .update_global_config(&config)
                .await
                .map_err(RpcError::Internal)?;
            if restarted {
                crate::mode::controller::resync_routes(&ctx.state)
                    .await
                    .map_err(RpcError::Internal)?;
            }
            Ok(json!(null))
        }
        "get_proxy_client_host" => Ok(json!(
            crate::settings::get_proxy_client_host().unwrap_or_default()
        )),
        "set_proxy_client_host" => {
            let host = arg::<String>(&args, "host")?;
            crate::settings::set_proxy_client_host(&host)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            crate::mode::controller::resync_routes(&ctx.state)
                .await
                .map_err(RpcError::Internal)?;
            Ok(json!(null))
        }
        "get_proxy_config_for_app" => {
            let app_str = arg::<String>(&args, "appType")?;
            let app = require_proxy_app(&app_str)?;
            let config = ctx
                .state
                .db
                .get_proxy_config_for_app(&app)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(config)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "update_proxy_config_for_app" => {
            let mut config = arg::<crate::proxy::types::AppProxyConfig>(&args, "config")?;
            let app = require_proxy_app(&config.app_type)?;
            let circuit_config = crate::proxy::CircuitBreakerConfig::from(&config);
            config.enabled = crate::mode::current::is_proxy(&app);
            let app_type_str = config.app_type.clone();
            ctx.state
                .db
                .update_proxy_config_for_app(config)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            ctx.state
                .proxy_service
                .update_circuit_breaker_config_for_app(&app_type(&app_type_str)?, circuit_config)
                .await
                .map_err(RpcError::Internal)?;
            Ok(json!(null))
        }
        "get_pricing_model_source" => {
            let app_str = arg::<String>(&args, "appType")?;
            let app_type = app_type_of(&app_str)?;
            let source = ctx
                .state
                .db
                .get_pricing_model_source(&app_type)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(source))
        }
        "set_pricing_model_source" => {
            let app_str = arg::<String>(&args, "appType")?;
            let app_type = app_type_of(&app_str)?;
            let value = arg::<String>(&args, "value")?;
            ctx.state
                .db
                .set_pricing_model_source(&app_type, &value)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(null))
        }
        "is_proxy_running" => Ok(json!(ctx.state.proxy_service.is_running().await)),
        "is_live_takeover_active" => {
            let status = ctx
                .state
                .proxy_service
                .get_takeover_status()
                .await
                .map_err(RpcError::Internal)?;
            Ok(json!(status.claude
                || status.codex
                || status.gemini
                || status.grokbuild
                || status.claude_desktop))
        }
        "switch_proxy_provider" => {
            let app_str = arg::<String>(&args, "appType")?;
            let provider_id = arg::<String>(&args, "providerId")?;
            let app = require_mode_app(&app_str)?;
            crate::mode::controller::set_route(&ctx.state, &app, &provider_id)
                .await
                .map_err(RpcError::Internal)?;
            ctx.events.publish(
                "provider-switched",
                json!({ "appType": app_str, "providerId": provider_id }),
            );
            Ok(json!(null))
        }
        "get_provider_health" => {
            let provider_id = arg::<String>(&args, "providerId")?;
            let app_str = arg::<String>(&args, "appType")?;
            let app_type = require_mode_app(&app_str)?;
            let health = ctx
                .state
                .db
                .get_provider_health(&provider_id, &app_type)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(health)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "reset_circuit_breaker" => {
            let provider_id = arg::<String>(&args, "providerId")?;
            let app_str = arg::<String>(&args, "appType")?;
            let app_type = require_proxy_app(&app_str)?;
            // web-fork: 上游把重置熔断器并入 update_provider_health_with_threshold。
            ctx.state
                .db
                .update_provider_health_with_threshold(
                    &provider_id,
                    &app_type,
                    true,
                    None,
                    crate::proxy::CircuitBreakerConfig::default().failure_threshold,
                )
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            ctx.events.publish(
                "provider-health-updated",
                json!({ "providerId": provider_id, "appType": app_str }),
            );
            Ok(json!(null))
        }
        "get_circuit_breaker_config" => Ok(serde_json::to_value(
            ctx.state
                .db
                .get_rectifier_config()
                .map_err(|e| RpcError::Internal(e.to_string()))?,
        )
        .map_err(|e| RpcError::Internal(e.to_string()))?),
        "update_circuit_breaker_config" => {
            // web-fork: 上游 v4.0.40 全局熔断器配置并入 per-app 熔断器 / 整流器配置，
            // 这里对全部支持本地路由的应用逐个套用同一份配置。
            let config = arg::<crate::proxy::CircuitBreakerConfig>(&args, "config")?;
            for app in crate::app_config::AppType::all().filter(|t| t.spec().local_proxy) {
                let mut app_config = ctx
                    .state
                    .db
                    .get_proxy_config_for_app(&app)
                    .await
                    .map_err(|e| RpcError::Internal(e.to_string()))?;
                app_config.circuit_failure_threshold = config.failure_threshold;
                app_config.circuit_success_threshold = config.success_threshold;
                app_config.circuit_timeout_seconds = config.timeout_seconds as u32;
                app_config.circuit_error_rate_threshold = config.error_rate_threshold;
                app_config.circuit_min_requests = config.min_requests;
                ctx.state
                    .db
                    .update_proxy_config_for_app(app_config)
                    .await
                    .map_err(|e| RpcError::Internal(e.to_string()))?;
                ctx.state
                    .proxy_service
                    .update_circuit_breaker_config_for_app(&app, config.clone())
                    .await
                    .map_err(RpcError::Internal)?;
            }
            Ok(json!(null))
        }
        "get_circuit_breaker_stats" => Ok(json!(null)),
        "restart_codex_app_server_daemon" => {
            let outcome = crate::services::provider::codex_direct::off_runtime(|| {
                crate::services::provider::codex_client_catalog::restart_daemon(
                    &crate::live::engine::DeviceStore::for_device(),
                )
            })
            .await
            .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(outcome)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "acknowledge_codex_stale_clients" => {
            crate::services::provider::codex_direct::off_runtime(|| {
                crate::services::provider::codex_client_catalog::acknowledge(
                    &crate::live::engine::DeviceStore::for_device(),
                )
            })
            .await
            .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(null))
        }
        "adopt_codex_stack_catalog" => {
            let hint = crate::mode::controller::adopt_codex_stack_catalog(&ctx.state)
                .await
                .map_err(RpcError::Internal)?;
            Ok(json!(hint))
        }
        "get_failover_queue" => {
            let app_type = arg::<String>(&args, "appType")?;
            require_proxy_app(&app_type)?;
            let app = app_type_of(&app_type)?;
            let queue = ctx
                .state
                .db
                .get_failover_queue(&app)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(queue)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_available_providers_for_failover" => {
            let app_type = arg::<String>(&args, "appType")?;
            require_proxy_app(&app_type)?;
            let app = app_type_of(&app_type)?;
            let providers = ctx
                .state
                .db
                .get_failover_providers(&app)
                .map_err(|e| RpcError::Internal(e.to_string()))?
                .into_iter()
                .filter(|provider| {
                    crate::proxy::provider_router::provider_supports_failover(
                        &app, provider,
                    )
                })
                .collect::<Vec<_>>();
            Ok(serde_json::to_value(providers)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "add_to_failover_queue" => {
            let app_type = arg::<String>(&args, "appType")?;
            let provider_id = arg::<String>(&args, "providerId")?;
            require_proxy_app(&app_type)?;
            let app = app_type_of(&app_type)?;
            let provider = ctx
                .state
                .db
                .get_provider_by_id(&provider_id, &app)
                .map_err(|e| RpcError::Internal(e.to_string()))?
                .ok_or_else(|| RpcError::BadRequest(format!("供应商不存在: {provider_id}")))?;
            if !crate::proxy::provider_router::provider_supports_failover(
                &app, &provider,
            ) {
                return Err(RpcError::BadRequest(
                    "该供应商不支持自动故障转移".into(),
                ));
            }
            ctx.state
                .db
                .add_to_failover_queue(&app, &provider_id)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(null))
        }
        "remove_from_failover_queue" => {
            let app_type = arg::<String>(&args, "appType")?;
            let provider_id = arg::<String>(&args, "providerId")?;
            let app = require_proxy_app(&app_type)?;
            ctx.state
                .db
                .remove_from_failover_queue(&app, &provider_id)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(null))
        }
        "get_auto_failover_enabled" => {
            let app_type = arg::<String>(&args, "appType")?;
            require_proxy_app(&app_type)?;
            let config = ctx
                .state
                .db
                .get_proxy_config_for_app(&app_type_of(&app_type)?)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(config.auto_failover_enabled))
        }
        "set_auto_failover_enabled" => {
            let app_str = arg::<String>(&args, "appType")?;
            let enabled = arg::<bool>(&args, "enabled")?;
            require_proxy_app(&app_str)?;
            let app = app_type(&app_str)?;
            let mut config = ctx
                .state
                .db
                .get_proxy_config_for_app(&app)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            if enabled && !crate::mode::current::is_proxy(&app) {
                return Err(RpcError::BadRequest(
                    "需要先让该应用进入路由模式，再开启故障转移".into(),
                ));
            }
            let mut auto_added: Option<String> = None;
            let p1_provider_id = if enabled {
                let all_providers = ctx
                    .state
                    .db
                    .get_all_providers(&app)
                    .map_err(|e| RpcError::Internal(e.to_string()))?;
                let mut queue = ctx
                    .state
                    .db
                    .get_failover_queue(&app)
                    .map_err(|e| RpcError::Internal(e.to_string()))?
                    .into_iter()
                    .filter(|item| {
                        all_providers.get(&item.provider_id).is_some_and(|provider| {
                            crate::proxy::provider_router::provider_supports_failover(
                                &app, provider,
                            )
                        })
                    })
                    .collect::<Vec<_>>();
                if queue.is_empty() {
                    let current_id = crate::mode::current::provider_for(
                        &ctx.state.db,
                        &app,
                        crate::mode::current::Purpose::InUse,
                    )
                    .map_err(|e| RpcError::Internal(e.to_string()))?
                    .ok_or_else(|| {
                        RpcError::BadRequest(
                            "故障转移队列为空，且未设置当前供应商，无法开启故障转移".into(),
                        )
                    })?;
                    ctx.state
                        .db
                        .add_to_failover_queue(&app, &current_id)
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                    auto_added = Some(current_id);
                    queue = ctx
                        .state
                        .db
                        .get_failover_queue(&app)
                        .map_err(|e| RpcError::Internal(e.to_string()))?
                        .into_iter()
                        .filter(|item| {
                            all_providers.get(&item.provider_id).is_some_and(|provider| {
                                crate::proxy::provider_router::provider_supports_failover(
                                    &app, provider,
                                )
                            })
                        })
                        .collect();
                }
                queue
                    .first()
                    .map(|item| item.provider_id.clone())
                    .ok_or_else(|| {
                        RpcError::BadRequest("故障转移队列为空，无法开启故障转移".into())
                    })?
            } else {
                String::new()
            };

            if enabled {
                if let Err(error) = crate::mode::controller::switch_route_for_failover_locked(
                    &ctx.state,
                    &app,
                    &p1_provider_id,
                )
                .await
                {
                    if let Some(provider_id) = auto_added {
                        let _ = ctx
                            .state
                            .db
                            .remove_from_failover_queue(&app, &provider_id);
                    }
                    return Err(RpcError::Internal(error));
                }
            }

            config.auto_failover_enabled = enabled;
            config.enabled = crate::mode::current::is_proxy(&app);
            ctx.state
                .db
                .update_proxy_config_for_app(config)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;

            if enabled {
                ctx.events.publish(
                    "provider-switched",
                    json!({
                        "appType": app_str,
                        "providerId": p1_provider_id,
                        "source": "failoverEnabled"
                    }),
                );
            }
            Ok(json!(null))
        }
        "list_sessions" => {
            let sessions = tokio::task::spawn_blocking(crate::session_manager::scan_sessions)
                .await
                .map_err(|e| RpcError::Internal(format!("扫描会话失败: {e}")))?;
            Ok(serde_json::to_value(sessions)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_session_messages" => {
            let provider_id = arg::<String>(&args, "providerId")?;
            let source_path = arg::<String>(&args, "sourcePath")?;
            let messages = tokio::task::spawn_blocking(move || {
                crate::session_manager::load_transcript(&provider_id, &source_path)
                    .map(|loaded| loaded.transcript.messages.clone())
            })
            .await
            .map_err(|e| RpcError::Internal(format!("读取会话消息失败: {e}")))??;
            Ok(serde_json::to_value(messages)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_session_block_content" => {
            let provider_id = arg::<String>(&args, "providerId")?;
            let source_path = arg::<String>(&args, "sourcePath")?;
            let content_ref = arg::<crate::session_manager::model::ContentRef>(
                &args,
                "contentRef",
            )?;
            let offset = optional_arg::<u32>(&args, "offset")?;
            let limit = optional_arg::<u32>(&args, "limit")?;
            let block = tokio::task::spawn_blocking(move || {
                let source = crate::session_manager::content::validate_source(
                    &provider_id,
                    &source_path,
                )?;
                let full =
                    crate::session_manager::content::resolve_content_ref(&source, &content_ref)?;
                Ok::<_, String>(crate::session_manager::content::paginate(
                    &full, offset, limit,
                ))
            })
            .await
            .map_err(|e| RpcError::Internal(format!("读取会话内容失败: {e}")))??;
            Ok(serde_json::to_value(block)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "delete_session" => {
            let provider_id = arg::<String>(&args, "providerId")?;
            let session_id = arg::<String>(&args, "sessionId")?;
            let source_path = arg::<String>(&args, "sourcePath")?;
            let deleted = tokio::task::spawn_blocking(move || {
                crate::session_manager::delete_session(&provider_id, &session_id, &source_path)
            })
            .await
            .map_err(|e| RpcError::Internal(format!("删除会话失败: {e}")))??;
            Ok(json!(deleted))
        }
        "delete_sessions" => {
            let items = arg::<Vec<crate::session_manager::DeleteSessionRequest>>(
                &args, "items",
            )?;
            let outcomes = tokio::task::spawn_blocking(move || {
                crate::session_manager::delete_sessions(&items)
            })
            .await
            .map_err(|e| RpcError::Internal(format!("批量删除会话失败: {e}")))?;
            Ok(serde_json::to_value(outcomes)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "has_codex_unify_history_backup" => Ok(json!(
            crate::codex_history_migration::has_codex_official_history_unify_backup()
        )),
        "codex_forces_multi_agent_v2" => {
            let text = crate::codex_config::read_codex_config_text()
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(crate::codex_config::codex_config_forces_multi_agent_v2(
                &text
            )))
        }
        "get_codex_session_compression" => Ok(json!(
            crate::services::codex_session_compression::is_enabled()
                .map_err(|e| RpcError::Internal(e.to_string()))?
        )),
        "set_codex_session_compression" => {
            let enabled = arg::<bool>(&args, "enabled")?;
            let db = ctx.state.db.clone();
            let result = tokio::task::spawn_blocking(move || {
                crate::services::codex_session_compression::set_enabled(&db, enabled)
            })
            .await
            .map_err(|e| RpcError::Internal(format!("设置会话压缩失败: {e}")))??;
            Ok(json!(result))
        }
        "get_codex_sessions_disk_usage" => {
            let usage = tokio::task::spawn_blocking(
                crate::services::codex_session_compression::sessions_disk_usage,
            )
            .await
            .map_err(|e| RpcError::Internal(format!("读取会话磁盘占用失败: {e}")))?;
            Ok(json!(usage))
        }
        "restore_codex_unified_history" => {
            let outcome = tokio::task::spawn_blocking(|| {
                crate::codex_history_migration::restore_codex_official_history_from_backups()
            })
            .await
            .map_err(|e| RpcError::Internal(format!("恢复统一会话历史失败: {e}")))??;
            Ok(json!({
                "restoredJsonlFiles": outcome.restored_jsonl_files,
                "restoredStateRows": outcome.restored_state_rows,
                "skippedReason": outcome.skipped_reason,
            }))
        }
        "get_rectifier_config" => Ok(serde_json::to_value(
            ctx.state
                .db
                .get_rectifier_config()
                .map_err(|e| RpcError::Internal(e.to_string()))?,
        )
        .map_err(|e| RpcError::Internal(e.to_string()))?),
        "set_rectifier_config" => {
            let config = arg::<crate::proxy::types::RectifierConfig>(&args, "config")?;
            ctx.state
                .db
                .set_rectifier_config(&config)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(true))
        }
        "get_optimizer_config" => Ok(serde_json::to_value(
            ctx.state
                .db
                .get_optimizer_config()
                .map_err(|e| RpcError::Internal(e.to_string()))?,
        )
        .map_err(|e| RpcError::Internal(e.to_string()))?),
        "set_optimizer_config" => {
            let config = arg::<crate::proxy::types::OptimizerConfig>(&args, "config")?;
            ctx.state
                .db
                .set_optimizer_config(&config)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(true))
        }
        "get_copilot_optimizer_config" => Ok(serde_json::to_value(
            ctx.state
                .db
                .get_copilot_optimizer_config()
                .map_err(|e| RpcError::Internal(e.to_string()))?,
        )
        .map_err(|e| RpcError::Internal(e.to_string()))?),
        "set_copilot_optimizer_config" => {
            let config =
                arg::<crate::proxy::types::CopilotOptimizerConfig>(&args, "config")?;
            let json = serde_json::to_string(&config)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            ctx.state
                .db
                .set_setting("copilot_optimizer_config", &json)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(true))
        }
        "get_log_config" => Ok(serde_json::to_value(
            ctx.state
                .db
                .get_log_config()
                .map_err(|e| RpcError::Internal(e.to_string()))?,
        )
        .map_err(|e| RpcError::Internal(e.to_string()))?),
        "set_log_config" => {
            let config = arg::<crate::proxy::types::LogConfig>(&args, "config")?;
            ctx.state
                .db
                .set_log_config(&config)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            log::set_max_level(config.to_level_filter());
            Ok(json!(true))
        }
        "auth_get_status" | "auth_list_accounts" => {
            let provider = arg::<String>(&args, "authProvider")?;
            ensure_auth_provider(&provider)?;
            let (authenticated, default_account_id, migration_error, accounts) =
                auth_snapshot(ctx, &provider).await?;
            if command == "auth_list_accounts" {
                Ok(json!(accounts))
            } else {
                Ok(json!({
                    "provider": provider,
                    "authenticated": authenticated,
                    "defaultAccountId": default_account_id,
                    "migrationError": migration_error,
                    "accounts": accounts,
                }))
            }
        }
        "auth_start_login" => {
            let provider = arg::<String>(&args, "authProvider")?;
            ensure_auth_provider(&provider)?;
            let github_domain = optional_arg::<String>(&args, "githubDomain")?;
            let target_account_id = optional_arg::<String>(&args, "targetAccountId")?;
            let login_method = optional_arg::<String>(&args, "loginMethod")?
                .unwrap_or_else(|| "device_code".to_string());
            if login_method != "device_code"
                && !(provider == AUTH_CODEX
                    || (provider == AUTH_STEPCODE && login_method == "browser"))
            {
                return Err(RpcError::BadRequest(
                    "Unsupported login method for this auth provider".into(),
                ));
            }
            if login_method == "browser" && provider != AUTH_STEPCODE {
                return Err(RpcError::BadRequest(
                    "Web 模式无法接收浏览器登录回调，请改用设备代码登录".into(),
                ));
            }
            if provider == AUTH_GROKBUILD_DESKTOP {
                return Err(RpcError::BadRequest(
                    "Grok Build Desktop accounts are imported from the desktop app's current sign-in".into(),
                ));
            }
            let response = match provider.as_str() {
                AUTH_COPILOT => {
                    if target_account_id.is_some() {
                        return Err(RpcError::BadRequest(
                            "定向重新登录仅支持 Codex OAuth".into(),
                        ));
                    }
                    ctx.copilot
                        .read()
                        .await
                        .start_device_flow(github_domain.as_deref())
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?
                }
                AUTH_CODEX => ctx
                    .state
                    .codex_oauth_manager
                    .start_device_flow(target_account_id.as_deref())
                    .await
                    .map_err(|e| RpcError::Internal(e.to_string()))?,
                AUTH_XAI => {
                    if target_account_id.is_some() {
                        return Err(RpcError::BadRequest(
                            "定向重新登录仅支持 Codex OAuth".into(),
                        ));
                    }
                    ctx.xai
                        .read()
                        .await
                        .start_device_flow()
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?
                }
                AUTH_AGY => {
                    if target_account_id.is_some() {
                        return Err(RpcError::BadRequest(
                            "定向重新登录仅支持 Codex OAuth".into(),
                        ));
                    }
                    let start = ctx
                        .agy
                        .start_login()
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                    return Ok(json!({
                        "provider": provider,
                        "deviceCode": start.flow_id,
                        "userCode": "",
                        "verificationUri": "", // web-fork: LoginStart no longer exposes auth_url; frontend opens the terminal flow
                        "expiresIn": start.expires_in,
                        "interval": 1,
                        "browserOpened": false,
                    }));
                }
                AUTH_CLAUDE => {
                    if target_account_id.is_some() {
                        return Err(RpcError::BadRequest(
                            "定向重新登录仅支持 Codex OAuth".into(),
                        ));
                    }
                    let start = ctx
                        .claude_accounts
                        .start_login(true)
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                    return Ok(json!({
                        "provider": provider,
                        "deviceCode": start.flow_id,
                        "userCode": "",
                        "verificationUri": "", // web-fork: LoginStart no longer exposes auth_url; frontend opens the terminal flow
                        "expiresIn": start.expires_in,
                        "interval": 1,
                        "browserOpened": start.browser_opened,
                    }));
                }
                AUTH_STEPCODE => {
                    if target_account_id.is_some() {
                        return Err(RpcError::BadRequest(
                            "定向重新登录仅支持 Codex OAuth".into(),
                        ));
                    }
                    let start = ctx
                        .stepcode_accounts
                        .start_login(github_domain.as_deref())
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                    return Ok(json!({
                        "provider": provider,
                        "deviceCode": start.flow_id,
                        "userCode": "",
                        "verificationUri": start.verification_uri,
                        "expiresIn": start.expires_in,
                        "interval": start.interval,
                        "browserOpened": false,
                    }));
                }
                _ => unreachable!(),
            };
            Ok(json!({
                "provider": provider,
                "deviceCode": response.device_code,
                "userCode": response.user_code,
                "verificationUri": response.verification_uri,
                "expiresIn": response.expires_in,
                "interval": response.interval,
                "browserOpened": false,
            }))
        }
        "auth_poll_for_account" => {
            let provider = arg::<String>(&args, "authProvider")?;
            ensure_auth_provider(&provider)?;
            let device_code = arg::<String>(&args, "deviceCode")?;
            let github_domain = optional_arg::<String>(&args, "githubDomain")?;
            match provider.as_str() {
                AUTH_COPILOT => {
                    let manager = ctx.copilot.write().await;
                    match manager
                        .poll_for_token(&device_code, github_domain.as_deref())
                        .await
                    {
                        Ok(account) => {
                            let default_id =
                                manager.get_status().await.default_account_id;
                            match account {
                                Some(account) => Ok(serde_json::to_value(
                                    crate::commands::map_account(
                                        &provider,
                                        account,
                                        default_id.as_deref(),
                                    ),
                                )
                                .map_err(|e| RpcError::Internal(e.to_string()))?),
                                None => Ok(json!(null)),
                            }
                        }
                        Err(crate::proxy::providers::copilot_auth::CopilotAuthError::AuthorizationPending) => {
                            Ok(json!(null))
                        }
                        Err(e) => Err(RpcError::Internal(e.to_string())),
                    }
                }
                AUTH_CODEX => {
                    let manager = &ctx.state.codex_oauth_manager;
                    let proxy = ctx.state.proxy_service.clone();
                    match manager
                        .poll_for_token(&device_code, || async {
                            proxy.lock_switch_for_app(AppType::Codex.as_str()).await
                        })
                        .await
                    {
                        Ok(account) => {
                            let default_id =
                                manager.get_status().await.default_account_id;
                            match account {
                                Some(account) => Ok(serde_json::to_value(
                                    crate::commands::map_account(
                                        &provider,
                                        account,
                                        default_id.as_deref(),
                                    ),
                                )
                                .map_err(|e| RpcError::Internal(e.to_string()))?),
                                None => Ok(json!(null)),
                            }
                        }
                        Err(crate::proxy::providers::codex_oauth_auth::CodexOAuthError::AuthorizationPending) => {
                            Ok(json!(null))
                        }
                        Err(e) => Err(RpcError::Internal(e.to_string())),
                    }
                }
                AUTH_XAI => {
                    let manager = ctx.xai.write().await;
                    match manager.poll_for_token(&device_code).await {
                        Ok(account) => {
                            let default_id =
                                manager.get_status().await.default_account_id;
                            match account {
                                Some(account) => Ok(serde_json::to_value(
                                    crate::commands::map_xai_account(
                                        account,
                                        default_id.as_deref(),
                                    ),
                                )
                                .map_err(|e| RpcError::Internal(e.to_string()))?),
                                None => Ok(json!(null)),
                            }
                        }
                        Err(crate::proxy::providers::xai_oauth_auth::XaiOAuthError::AuthorizationPending) => {
                            Ok(json!(null))
                        }
                        Err(e) => Err(RpcError::Internal(e.to_string())),
                    }
                }
                AUTH_AGY => {
                    let account = ctx
                        .agy
                        .poll_login(&device_code)
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                    let Some(account) = account else {
                        return Ok(json!(null));
                    };
                    let current = ctx
                        .agy
                        .status()
                        .await
                        .ok()
                        .and_then(|status| status.current_account_id);
                    Ok(serde_json::to_value(crate::commands::map_agy_account(
                        account,
                        current.as_deref(),
                    ))
                    .map_err(|e| RpcError::Internal(e.to_string()))?)
                }
                AUTH_CLAUDE => {
                    let account = ctx
                        .claude_accounts
                        .poll_login(&device_code)
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                    if account.is_some() {
                        crate::services::provider::claude_official::refresh_live_after_account_change(
                            &ctx.state,
                            &ctx.claude_accounts,
                        )
                        .await
                        .map_err(RpcError::Internal)?;
                    }
                    match account {
                        Some(account) => Ok(serde_json::to_value(
                            crate::commands::map_claude_account(account),
                        )
                        .map_err(|e| RpcError::Internal(e.to_string()))?),
                        None => Ok(json!(null)),
                    }
                }
                AUTH_STEPCODE => {
                    let account = ctx
                        .stepcode_accounts
                        .poll_login(&device_code)
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                    let Some(account) = account else {
                        return Ok(json!(null));
                    };
                    let current = ctx.stepcode_accounts.active_account_id().await;
                    Ok(serde_json::to_value(crate::commands::map_stepcode_account(
                        account,
                        current.as_deref(),
                    ))
                    .map_err(|e| RpcError::Internal(e.to_string()))?)
                }
                AUTH_GROKBUILD_DESKTOP => Err(RpcError::BadRequest(
                    "Grok Build Desktop accounts are imported from the desktop app's current sign-in".into(),
                )),
                _ => unreachable!(),
            }
        }
        "auth_cancel_login" => {
            let provider = arg::<String>(&args, "authProvider")?;
            ensure_auth_provider(&provider)?;
            let device_code = arg::<String>(&args, "deviceCode")?;
            match provider.as_str() {
                AUTH_CODEX => Ok(json!(
                    ctx.state
                        .codex_oauth_manager
                        .cancel_device_flow(&device_code)
                        .await
                )),
                AUTH_AGY => Ok(json!(ctx.agy.cancel_login(&device_code).await)),
                AUTH_CLAUDE => Ok(json!(
                    ctx.claude_accounts.cancel_login(&device_code).await
                )),
                AUTH_STEPCODE => Ok(json!(
                    ctx.stepcode_accounts.cancel_login(&device_code).await
                )),
                _ => Err(RpcError::BadRequest(
                    "登录取消仅支持 Codex OAuth".into(),
                )),
            }
        }
        "auth_remove_account" => {
            let provider = arg::<String>(&args, "authProvider")?;
            ensure_auth_provider(&provider)?;
            let account_id = arg::<String>(&args, "accountId")?;
            match provider.as_str() {
                AUTH_COPILOT => {
                    ctx.copilot
                        .write()
                        .await
                        .remove_account(&account_id)
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                }
                AUTH_CODEX => {
                    let _guard = ctx
                        .state
                        .proxy_service
                        .lock_switch_for_app(AppType::Codex.as_str())
                        .await;
                    ctx.state
                        .codex_oauth_manager
                        .remove_account(&account_id)
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                    ctx.state
                        .db
                        .unbind_codex_managed_accounts(&[account_id.clone()])
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                }
                AUTH_XAI => {
                    ctx.xai
                        .write()
                        .await
                        .remove_account(&account_id)
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                }
                AUTH_AGY => {
                    ctx.agy
                        .remove(&account_id)
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                }
                AUTH_CLAUDE => {
                    ctx.claude_accounts
                        .remove(&account_id)
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                    crate::services::provider::claude_official::refresh_live_after_account_change(
                        &ctx.state,
                        &ctx.claude_accounts,
                    )
                    .await
                    .map_err(RpcError::Internal)?;
                }
                AUTH_STEPCODE => {
                    ctx.stepcode_accounts
                        .remove_account(&account_id)
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                }
                AUTH_GROKBUILD_DESKTOP => {
                    let manager = ctx.grokbuild_desktop_accounts.clone();
                    tokio::task::spawn_blocking(move || manager.remove(&account_id))
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                }
                _ => unreachable!(),
            }
            Ok(json!(null))
        }
        "auth_set_default_account" => {
            let provider = arg::<String>(&args, "authProvider")?;
            ensure_auth_provider(&provider)?;
            let account_id = arg::<String>(&args, "accountId")?;
            match provider.as_str() {
                AUTH_COPILOT => {
                    ctx.copilot
                        .write()
                        .await
                        .set_default_account(&account_id)
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                }
                AUTH_CODEX => {
                    ctx.state
                        .codex_oauth_manager
                        .set_default_account(&account_id)
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                }
                AUTH_XAI => {
                    ctx.xai
                        .write()
                        .await
                        .set_default_account(&account_id)
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                }
                AUTH_AGY => {
                    ctx.agy
                        .switch_to(&account_id)
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                }
                AUTH_CLAUDE => {
                    return Err(RpcError::BadRequest(
                        "Claude 账号通过绑定它的官方供应商卡使用".into(),
                    ));
                }
                AUTH_STEPCODE => {
                    ctx.stepcode_accounts
                        .switch_to(&account_id)
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                }
                AUTH_GROKBUILD_DESKTOP => {
                    let manager = ctx.grokbuild_desktop_accounts.clone();
                    tokio::task::spawn_blocking(move || manager.switch_to(&account_id))
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                }
                _ => unreachable!(),
            }
            Ok(json!(null))
        }
        "auth_logout" => {
            let provider = arg::<String>(&args, "authProvider")?;
            ensure_auth_provider(&provider)?;
            match provider.as_str() {
                AUTH_COPILOT => {
                    ctx.copilot
                        .write()
                        .await
                        .clear_auth()
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                }
                AUTH_CODEX => {
                    let _guard = ctx
                        .state
                        .proxy_service
                        .lock_switch_for_app(AppType::Codex.as_str())
                        .await;
                    let removed: Vec<String> = ctx
                        .state
                        .codex_oauth_manager
                        .list_accounts()
                        .await
                        .into_iter()
                        .map(|account| account.id)
                        .collect();
                    ctx.state
                        .codex_oauth_manager
                        .clear_auth()
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                    ctx.state
                        .db
                        .unbind_codex_managed_accounts(&removed)
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                }
                AUTH_XAI => {
                    ctx.xai
                        .write()
                        .await
                        .clear_auth()
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                }
                AUTH_AGY => {
                    ctx.agy
                        .remove_all()
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                }
                AUTH_CLAUDE => {
                    ctx.claude_accounts
                        .remove_all()
                        .await
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                    crate::services::provider::claude_official::refresh_live_after_account_change(
                        &ctx.state,
                        &ctx.claude_accounts,
                    )
                    .await
                    .map_err(RpcError::Internal)?;
                }
                AUTH_STEPCODE => {
                    return Err(RpcError::BadRequest(
                        "Step Code 账号请逐个删除".into(),
                    ));
                }
                AUTH_GROKBUILD_DESKTOP => {
                    return Err(RpcError::BadRequest(
                        "Grok Build Desktop 账号请逐个删除".into(),
                    ));
                }
                _ => unreachable!(),
            }
            Ok(json!(null))
        }
        "copilot_start_device_flow" => {
            let domain = optional_arg::<String>(&args, "githubDomain")?;
            let response = ctx
                .copilot
                .read()
                .await
                .start_device_flow(domain.as_deref())
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(response)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "copilot_poll_for_auth" | "copilot_poll_for_account" => {
            let device_code = arg::<String>(&args, "deviceCode")?;
            let domain = optional_arg::<String>(&args, "githubDomain")?;
            let manager = ctx.copilot.write().await;
            match manager
                .poll_for_token(&device_code, domain.as_deref())
                .await
            {
                Ok(account) => {
                    if command == "copilot_poll_for_auth" {
                        Ok(json!(account.is_some()))
                    } else {
                        Ok(serde_json::to_value(account)
                            .map_err(|e| RpcError::Internal(e.to_string()))?)
                    }
                }
                Err(crate::proxy::providers::copilot_auth::CopilotAuthError::AuthorizationPending) => {
                    Ok(if command == "copilot_poll_for_auth" {
                        json!(false)
                    } else {
                        json!(null)
                    })
                }
                Err(e) => Err(RpcError::Internal(e.to_string())),
            }
        }
        "copilot_list_accounts" => {
            let accounts = ctx.copilot.read().await.list_accounts().await;
            Ok(serde_json::to_value(accounts)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "copilot_remove_account" => {
            let account_id = arg::<String>(&args, "accountId")?;
            ctx.copilot
                .write()
                .await
                .remove_account(&account_id)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(null))
        }
        "copilot_set_default_account" => {
            let account_id = arg::<String>(&args, "accountId")?;
            ctx.copilot
                .write()
                .await
                .set_default_account(&account_id)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(null))
        }
        "copilot_get_auth_status" => {
            let status = ctx.copilot.read().await.get_status().await;
            Ok(serde_json::to_value(status)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "copilot_is_authenticated" => Ok(json!(
            ctx.copilot.read().await.get_status().await.authenticated
        )),
        "copilot_logout" => {
            ctx.copilot
                .write()
                .await
                .clear_auth()
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(null))
        }
        "copilot_get_token" => {
            let token = ctx
                .copilot
                .read()
                .await
                .get_valid_token()
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(token))
        }
        "copilot_get_token_for_account" => {
            let account_id = arg::<String>(&args, "accountId")?;
            let token = ctx
                .copilot
                .read()
                .await
                .get_valid_token_for_account(&account_id)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(token))
        }
        "copilot_get_models" => {
            let models = ctx
                .copilot
                .read()
                .await
                .fetch_models()
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(models)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "copilot_get_models_for_account" => {
            let account_id = arg::<String>(&args, "accountId")?;
            let models = ctx
                .copilot
                .read()
                .await
                .fetch_models_for_account(&account_id)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(models)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "copilot_get_usage" => {
            let usage = ctx
                .copilot
                .read()
                .await
                .fetch_usage()
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(usage)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "copilot_get_usage_for_account" => {
            let account_id = arg::<String>(&args, "accountId")?;
            let usage = ctx
                .copilot
                .read()
                .await
                .fetch_usage_for_account(&account_id)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(usage)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "list_daily_memory_files" => Ok(serde_json::to_value(
            crate::commands::list_daily_memory_files()
                .await
                .map_err(RpcError::Internal)?,
        )
        .map_err(|e| RpcError::Internal(e.to_string()))?),
        "read_daily_memory_file" => {
            let filename = arg::<String>(&args, "filename")?;
            Ok(json!(
                crate::commands::read_daily_memory_file(filename)
                    .await
                    .map_err(RpcError::Internal)?
            ))
        }
        "write_daily_memory_file" => {
            let filename = arg::<String>(&args, "filename")?;
            let content = arg::<String>(&args, "content")?;
            crate::commands::write_daily_memory_file(filename, content)
                .await
                .map_err(RpcError::Internal)?;
            Ok(json!(null))
        }
        "search_daily_memory_files" => {
            let query = arg::<String>(&args, "query")?;
            let results = crate::commands::search_daily_memory_files(query)
                .await
                .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(results)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "delete_daily_memory_file" => {
            let filename = arg::<String>(&args, "filename")?;
            crate::commands::delete_daily_memory_file(filename)
                .await
                .map_err(RpcError::Internal)?;
            Ok(json!(null))
        }
        "read_workspace_file" => {
            let filename = arg::<String>(&args, "filename")?;
            Ok(json!(
                crate::commands::read_workspace_file(filename)
                    .await
                    .map_err(RpcError::Internal)?
            ))
        }
        "write_workspace_file" => {
            let filename = arg::<String>(&args, "filename")?;
            let content = arg::<String>(&args, "content")?;
            crate::commands::write_workspace_file(filename, content)
                .await
                .map_err(RpcError::Internal)?;
            Ok(json!(null))
        }
        "parse_deeplink" => {
            let url = arg::<String>(&args, "url")?;
            let request = crate::deeplink::parse_deeplink_url(&url)
                .map_err(|e| RpcError::BadRequest(e.to_string()))?;
            Ok(serde_json::to_value(request)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "merge_deeplink_config" => {
            let request = arg::<crate::deeplink::DeepLinkImportRequest>(&args, "request")?;
            let merged = crate::commands::merge_deeplink_config(request)
                .map_err(|e| RpcError::BadRequest(e.to_string()))?;
            Ok(serde_json::to_value(merged)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "fetch_deeplink_icon" => {
            let url = arg::<String>(&args, "url")?;
            Ok(json!(crate::commands::fetch_deeplink_icon(url).await))
        }
        "import_from_deeplink_unified" => {
            let request = arg::<crate::deeplink::DeepLinkImportRequest>(&args, "request")?;
            import_deeplink_unified(ctx, request).await
        }
        "create_db_backup" => {
            let db = ctx.state.db.clone();
            let filename = tokio::task::spawn_blocking(move || match db.backup_database_file() {
                Ok(Some(path)) => Ok(path
                    .file_name()
                    .map(|f| f.to_string_lossy().into_owned())
                    .unwrap_or_default()),
                Ok(None) => Err("数据库文件不存在，已跳过备份".to_string()),
                Err(e) => Err(e.to_string()),
            })
            .await
            .map_err(|e| RpcError::Internal(format!("备份失败: {e}")))??;
            Ok(json!(filename))
        }
        "list_db_backups" => {
            let backups = crate::database::Database::list_backups()
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(backups)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "restore_db_backup" => {
            let filename = arg::<String>(&args, "filename")?;
            let state = ctx.state.clone();
            let db = ctx.state.db.clone();
            let _sync_guard = crate::services::sync_protocol::sync_mutex().lock().await;
            let (restored, warning) = tokio::task::spawn_blocking(move || {
                let restored = db.restore_from_backup(&filename)?;
                let warning = crate::commands::sync_support::post_sync_warning_from_result(Ok(
                    crate::commands::sync_support::run_post_import_sync(&state),
                ));
                Ok::<_, crate::error::AppError>((restored, warning))
            })
            .await
            .map_err(|e| RpcError::Internal(format!("恢复备份失败: {e}")))??;
            Ok(json!({ "backupId": restored, "warning": warning }))
        }
        "rename_db_backup" => {
            let old_filename = arg::<String>(&args, "oldFilename")?;
            let new_name = arg::<String>(&args, "newName")?;
            let renamed = crate::database::Database::rename_backup(&old_filename, &new_name)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(renamed))
        }
        "delete_db_backup" => {
            let filename = arg::<String>(&args, "filename")?;
            crate::database::Database::delete_backup(&filename)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(null))
        }
        "list_backup_locations" => {
            let locations = tokio::task::spawn_blocking(
                crate::services::backup_storage::list_locations,
            )
            .await
            .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(locations)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "delete_backup_location" => {
            let id = arg::<String>(&args, "id")?;
            let freed = tokio::task::spawn_blocking(move || {
                crate::services::backup_storage::delete_location(&id)
            })
            .await
            .map_err(|e| RpcError::Internal(e.to_string()))??;
            Ok(json!(freed))
        }
        "export_config_to_file" => {
            let file_path = arg::<String>(&args, "filePath")?;
            let path_for_job = file_path.clone();
            let db = ctx.state.db.clone();
            let result = tokio::task::spawn_blocking(move || {
                db.export_sql(std::path::Path::new(&path_for_job))
            })
            .await
            .map_err(|e| RpcError::Internal(format!("导出配置失败: {e}")))??;
            let _ = result;
            Ok(json!({
                "success": true,
                "message": "SQL exported successfully",
                "filePath": file_path,
            }))
        }
        "import_config_from_file" => {
            let file_path = arg::<String>(&args, "filePath")?;
            let db = ctx.state.db.clone();
            let _sync_guard = crate::services::sync_protocol::sync_mutex().lock().await;
            let backup_id = tokio::task::spawn_blocking(move || {
                db.import_sql(std::path::Path::new(&file_path))
            })
            .await
            .map_err(|e| RpcError::Internal(format!("导入配置失败: {e}")))??;
            Ok(json!({
                "success": true,
                "message": "SQL imported successfully",
                "backupId": backup_id,
            }))
        }
        "sync_current_providers_live" => {
            crate::services::ProviderService::sync_current_to_live(&ctx.state)?;
            Ok(json!({
                "success": true,
                "message": "Live configuration synchronized",
            }))
        }
        "get_balance" => {
            let base_url = arg::<String>(&args, "baseUrl")?;
            let api_key = arg::<String>(&args, "apiKey")?;
            let usage = crate::services::balance::get_balance(&base_url, &api_key).await?;
            Ok(serde_json::to_value(usage)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_coding_plan_quota" => {
            let base_url = arg::<String>(&args, "baseUrl")?;
            let api_key = arg::<String>(&args, "apiKey")?;
            let access_key_id = optional_arg::<String>(&args, "accessKeyId")?;
            let secret_access_key = optional_arg::<String>(&args, "secretAccessKey")?;
            let coding_plan_provider =
                optional_arg::<String>(&args, "codingPlanProvider")?;
            let team_organization_id =
                optional_arg::<String>(&args, "teamOrganizationId")?;
            let team_project_id = optional_arg::<String>(&args, "teamProjectId")?;
            let quota = crate::services::coding_plan::get_coding_plan_quota(
                &base_url,
                &api_key,
                access_key_id.as_deref(),
                secret_access_key.as_deref(),
                coding_plan_provider.as_deref(),
                team_organization_id.as_deref(),
                team_project_id.as_deref(),
            )
            .await
            .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(quota)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_subscription_quota" => {
            let tool = arg::<String>(&args, "tool")?;
            let quota = crate::services::subscription::get_subscription_quota(&tool)
                .await
                .map_err(RpcError::Internal)?;
            if let Ok(app_type) = AppType::from_str(&tool) {
                let app_str = app_type.as_str().to_string();
                ctx.state
                    .usage_cache
                    .put_subscription(app_type, quota.clone());
                ctx.events.publish(
                    "usage-cache-updated",
                    json!({
                        "kind": "subscription",
                        "appType": app_str,
                        "data": quota,
                    }),
                );
            }
            Ok(serde_json::to_value(quota)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_codex_oauth_quota" => {
            let account_id = optional_arg::<String>(&args, "accountId")?;
            let manager = &ctx.state.codex_oauth_manager;
            let resolved = match account_id {
                Some(id) => Some(id.trim().to_string()),
                None => manager.default_account_id().await,
            };
            let Some(id) = resolved else {
                return Ok(serde_json::to_value(
                    crate::services::subscription::SubscriptionQuota::not_found(
                        "codex_oauth",
                    ),
                )
                .map_err(|e| RpcError::Internal(e.to_string()))?);
            };
            let token = match manager.get_valid_token_for_account(&id).await {
                Ok(token) => token,
                Err(e) => {
                    return Ok(serde_json::to_value(
                        crate::services::subscription::SubscriptionQuota::error(
                            "codex_oauth",
                            crate::services::subscription::CredentialStatus::Expired,
                            format!("Codex OAuth token unavailable: {e}"),
                        ),
                    )
                    .map_err(|e| RpcError::Internal(e.to_string()))?)
                }
            };
            let chatgpt_account_id = manager
                .chatgpt_account_id_for_account(&id)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            let quota = crate::services::subscription::query_codex_quota(
                &token,
                Some(&chatgpt_account_id),
                "codex_oauth",
                "Codex OAuth access token expired or rejected. Please re-login via cc-switch.",
            )
            .await
            .map_err(RpcError::Internal)?;
            ctx.events.publish(
                "usage-cache-updated",
                json!({ "kind": "codex_oauth", "accountId": id, "data": quota }),
            );
            Ok(serde_json::to_value(quota)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_codex_oauth_models" => {
            let account_id = optional_arg::<String>(&args, "accountId")?;
            let manager = &ctx.state.codex_oauth_manager;
            let resolved = match account_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
            {
                Some(id) => Some(id.to_string()),
                None => manager.default_account_id().await,
            };
            let id = resolved.ok_or_else(|| {
                RpcError::BadRequest("没有可用的 ChatGPT 账号".into())
            })?;
            let token = manager
                .get_valid_token_for_account(&id)
                .await
                .map_err(|e| RpcError::Internal(format!("Codex OAuth token unavailable: {e}")))?;
            let chatgpt_account_id = manager
                .chatgpt_account_id_for_account(&id)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            let models = crate::services::codex_oauth_models::fetch_models_with_token_checked(
                &token,
                &chatgpt_account_id,
            )
            .await
            .map_err(|e| RpcError::Internal(e.into_message()))?;
            Ok(serde_json::to_value(models)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_xai_oauth_quota" => {
            let account_id = optional_arg::<String>(&args, "accountId")?;
            let manager = ctx.xai.read().await;
            let resolved = match account_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
            {
                Some(id) => Some(id.to_string()),
                None => manager.default_account_id().await,
            };
            let Some(id) = resolved else {
                return Ok(serde_json::to_value(
                    crate::services::subscription::SubscriptionQuota::not_found(
                        "xai_oauth",
                    ),
                )
                .map_err(|e| RpcError::Internal(e.to_string()))?);
            };
            let token = match manager.get_valid_token_for_account(&id).await {
                Ok(token) => token,
                Err(e) => {
                    return Ok(serde_json::to_value(
                        crate::services::subscription::SubscriptionQuota::error(
                            "xai_oauth",
                            crate::services::subscription::CredentialStatus::Expired,
                            format!("xAI OAuth token unavailable: {e}"),
                        ),
                    )
                    .map_err(|e| RpcError::Internal(e.to_string()))?)
                }
            };
            let quota = crate::services::subscription_grok::query_grok_quota(
                &token,
                "xai_oauth",
                "Please re-login via cc-switch.",
            )
            .await
            .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(quota)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_xai_oauth_models" => {
            let account_id = optional_arg::<String>(&args, "accountId")?;
            let manager = ctx.xai.read().await;
            let resolved = match account_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
            {
                Some(id) => Some(id.to_string()),
                None => manager.default_account_id().await,
            };
            let id = resolved.ok_or_else(|| {
                RpcError::BadRequest("没有可用的 xAI 账号".into())
            })?;
            let token = manager
                .get_valid_token_for_account(&id)
                .await
                .map_err(|e| RpcError::Internal(format!("xAI OAuth token unavailable: {e}")))?;
            let response = crate::proxy::http_client::get()
                .get(format!("{}/models", crate::proxy::providers::XAI_API_BASE_URL))
                .bearer_auth(token)
                .timeout(std::time::Duration::from_secs(15))
                .send()
                .await
                .map_err(|e| RpcError::Internal(format!("xAI models request failed: {e}")))?;
            if !response.status().is_success() {
                return Err(RpcError::Internal(format!(
                    "xAI models request failed: HTTP {}",
                    response.status()
                )));
            }
            let payload: Value = response
                .json()
                .await
                .map_err(|_| RpcError::Internal("xAI models response was not valid JSON".into()))?;
            let mut models: Vec<crate::services::model_fetch::FetchedModel> = payload["data"]
                .as_array()
                .map(|rows| {
                    rows.iter()
                        .filter_map(|row| {
                            Some(crate::services::model_fetch::FetchedModel {
                                id: row.get("id")?.as_str()?.to_string(),
                                owned_by: row
                                    .get("owned_by")
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            models.sort_by(|a, b| a.id.cmp(&b.id));
            Ok(serde_json::to_value(models)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_opencode_models" => Ok(serde_json::to_value(
            crate::commands::get_opencode_models()
                .await
                .map_err(RpcError::Internal)?,
        )
        .map_err(|e| RpcError::Internal(e.to_string()))?),
        "fetch_models_for_config" => {
            let base_url = arg::<String>(&args, "baseUrl")?;
            let api_key = arg::<String>(&args, "apiKey")?;
            let is_full_url = optional_arg::<bool>(&args, "isFullUrl")?;
            let models_url = optional_arg::<String>(&args, "modelsUrl")?;
            let custom_user_agent = optional_arg::<String>(&args, "customUserAgent")?;
            let api_format = optional_arg::<String>(&args, "apiFormat")?;
            let request_headers = optional_arg::<std::collections::BTreeMap<String, String>>(
                &args,
                "requestHeaders",
            )?;
            let models = crate::commands::fetch_models_for_config(
                base_url,
                api_key,
                is_full_url,
                models_url,
                custom_user_agent,
                api_format,
                request_headers,
                None, // web-fork: include_non_chat_models not exposed in the web provider form
            )
            .await
            .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(models)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "test_proxy_url" => {
            let url = arg::<String>(&args, "url")?;
            let result = crate::commands::test_proxy_url(url)
                .await
                .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(result)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "scan_local_proxies" => {
            let proxies = crate::commands::scan_local_proxies().await;
            Ok(serde_json::to_value(proxies)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "read_live_provider_settings" => {
            let app = arg::<String>(&args, "app")?;
            let value = crate::services::ProviderService::read_live_settings(app_type(&app)?)?;
            Ok(value)
        }
        "get_custom_endpoints" => {
            let app = arg::<String>(&args, "app")?;
            let provider_id = arg::<String>(&args, "providerId")?;
            let endpoints = crate::services::ProviderService::get_custom_endpoints(
                &ctx.state,
                app_type(&app)?,
                &provider_id,
            )?;
            Ok(serde_json::to_value(endpoints)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "add_custom_endpoint" => {
            let app = arg::<String>(&args, "app")?;
            let provider_id = arg::<String>(&args, "providerId")?;
            let url = arg::<String>(&args, "url")?;
            crate::services::ProviderService::add_custom_endpoint(
                &ctx.state,
                app_type(&app)?,
                &provider_id,
                url,
            )?;
            Ok(json!(null))
        }
        "remove_custom_endpoint" => {
            let app = arg::<String>(&args, "app")?;
            let provider_id = arg::<String>(&args, "providerId")?;
            let url = arg::<String>(&args, "url")?;
            crate::services::ProviderService::remove_custom_endpoint(
                &ctx.state,
                app_type(&app)?,
                &provider_id,
                url,
            )?;
            Ok(json!(null))
        }
        "update_endpoint_last_used" => {
            // web-fork: 上游 v4.0.40 移除了 update_endpoint_last_used（端点不再记录最近使用）。
            let _ = arg::<String>(&args, "app")?;
            let _ = arg::<String>(&args, "providerId")?;
            let _ = arg::<String>(&args, "url")?;
            Ok(json!(null))
        }
        "test_api_endpoints" => {
            let urls = arg::<Vec<String>>(&args, "urls")?;
            let timeout_secs = optional_arg::<u64>(&args, "timeoutSecs")?;
            let results = crate::services::SpeedtestService::test_endpoints(urls, timeout_secs)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(results)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_claude_desktop_status" => {
            let proxy_running = ctx.state.proxy_service.is_running().await;
            let status = crate::claude_desktop_config::get_status(
                ctx.state.db.as_ref(),
                proxy_running,
            )
            .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(status)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_claude_desktop_default_routes" => {
            let routes = crate::claude_desktop_config::default_proxy_routes();
            Ok(serde_json::to_value(routes)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "read_omo_local_file" => {
            let data = crate::services::OmoService::read_local_file(
                &crate::services::omo::STANDARD,
            )
            .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(data)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "read_omo_slim_local_file" => {
            let data = crate::services::OmoService::read_local_file(
                &crate::services::omo::SLIM,
            )
            .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(data)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_current_omo_provider_id" => {
            let provider = ctx
                .state
                .db
                .get_current_omo_provider(&AppType::OpenCode, "omo")
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(provider.map(|p| p.id).unwrap_or_default()))
        }
        "get_current_omo_slim_provider_id" => {
            let provider = ctx
                .state
                .db
                .get_current_omo_provider(&AppType::OpenCode, "omo-slim")
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(provider.map(|p| p.id).unwrap_or_default()))
        }
        "disable_current_omo" | "disable_current_omo_slim" => {
            let category = if command == "disable_current_omo" {
                "omo"
            } else {
                "omo-slim"
            };
            let providers = ctx
                .state
                .db
                .get_all_providers(&AppType::OpenCode)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            for (id, provider) in &providers {
                if provider.category.as_deref() == Some(category) {
                    ctx.state
                        .db
                        .clear_omo_provider_current(&AppType::OpenCode, id, category)
                        .map_err(|e| RpcError::Internal(e.to_string()))?;
                }
            }
            let flavor = if command == "disable_current_omo" {
                &crate::services::omo::STANDARD
            } else {
                &crate::services::omo::SLIM
            };
            crate::services::OmoService::delete_config_file(flavor)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(null))
        }
        "get_pi_current_state" => {
            let state = crate::services::pi_state::PiStateService::current(&ctx.state)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(state)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "update_pi_provider_usage_script" => {
            let app = arg::<String>(&args, "app")?;
            let id = arg::<String>(&args, "id")?;
            let usage_script = arg::<crate::provider::UsageScript>(&args, "usageScript")?;
            let updated = crate::services::ProviderService::update_pi_usage_script(
                &ctx.state,
                app_type(&app)?,
                &id,
                usage_script,
            )
            .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(updated))
        }
        "get_omp_current_state" => {
            let _guard = ctx
                .state
                .proxy_service
                .lock_switch_for_app("omp")
                .await;
            let enabled_provider_ids = crate::omp_config::get_providers()
                .map_err(|e| RpcError::Internal(e.to_string()))?
                .into_keys()
                .collect::<Vec<_>>();
            let default_provider_id =
                crate::omp_config::read_default_provider_id().unwrap_or_else(|error| {
                    log::warn!("Failed to read Oh My Pi default model: {error}");
                    None
                });
            Ok(json!({
                "enabledProviderIds": enabled_provider_ids,
                "defaultProviderId": default_provider_id,
            }))
        }
        "get_pi_session_discovery" => {
            let discovery = crate::session_manager::providers::pi::session_discovery();
            Ok(serde_json::to_value(discovery)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "import_opencode_providers_from_live" => {
            let count = crate::services::provider::import_opencode_providers_from_live(&ctx.state)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(count))
        }
        "import_openclaw_providers_from_live" => {
            let count = crate::services::provider::import_openclaw_providers_from_live(&ctx.state)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(count))
        }
        "import_hermes_providers_from_live" => {
            let count = crate::services::provider::import_hermes_providers_from_live(&ctx.state)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(count))
        }
        "get_openclaw_live_provider_ids" => {
            let providers = crate::openclaw_config::get_providers()
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(providers.keys().cloned().collect::<Vec<_>>()))
        }
        "get_hermes_live_provider_ids" => {
            let providers = crate::hermes_config::get_providers()
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(providers.keys().cloned().collect::<Vec<_>>()))
        }
        "get_openclaw_live_provider" => {
            let provider_id = arg::<String>(&args, "providerId")?;
            let provider = crate::openclaw_config::get_provider(&provider_id)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(provider))
        }
        "scan_openclaw_config_health" => {
            let warnings = crate::openclaw_config::scan_openclaw_config_health()
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(warnings)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_openclaw_default_model" => {
            let model = crate::openclaw_config::get_default_model()
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(model)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "set_openclaw_default_model" => {
            let model = arg::<crate::openclaw_config::OpenClawDefaultModel>(&args, "model")?;
            let outcome = crate::openclaw_config::set_default_model(&model)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(outcome)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_openclaw_model_catalog" => {
            let catalog = crate::openclaw_config::get_model_catalog()
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(catalog)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "set_openclaw_model_catalog" => {
            let catalog = arg::<
                std::collections::HashMap<String, crate::openclaw_config::OpenClawModelCatalogEntry>,
            >(&args, "catalog")?;
            let outcome = crate::openclaw_config::set_model_catalog(&catalog)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(outcome)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_openclaw_agents_defaults" => {
            let defaults = crate::openclaw_config::get_agents_defaults()
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(defaults)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "set_openclaw_agents_defaults" => {
            let defaults =
                arg::<crate::openclaw_config::OpenClawAgentsDefaults>(&args, "defaults")?;
            let outcome = crate::openclaw_config::set_agents_defaults(&defaults)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(outcome)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_openclaw_env" => {
            let env = crate::openclaw_config::get_env_config()
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(env)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "set_openclaw_env" => {
            let env = arg::<crate::openclaw_config::OpenClawEnvConfig>(&args, "env")?;
            let outcome = crate::openclaw_config::set_env_config(&env)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(outcome)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_openclaw_tools" => {
            let tools = crate::openclaw_config::get_tools_config()
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(tools)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "set_openclaw_tools" => {
            let tools = arg::<crate::openclaw_config::OpenClawToolsConfig>(&args, "tools")?;
            let outcome = crate::openclaw_config::set_tools_config(&tools)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(outcome)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_hermes_model_config" => {
            let config = crate::hermes_config::get_model_config()
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(config)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_hermes_memory" => {
            let kind = arg::<crate::hermes_config::MemoryKind>(&args, "kind")?;
            let content = crate::hermes_config::read_memory(kind)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(content))
        }
        "set_hermes_memory" => {
            let kind = arg::<crate::hermes_config::MemoryKind>(&args, "kind")?;
            let content = arg::<String>(&args, "content")?;
            crate::hermes_config::write_memory(kind, &content)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(null))
        }
        "get_hermes_memory_limits" => {
            let limits = crate::hermes_config::read_memory_limits()
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(limits)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "set_hermes_memory_enabled" => {
            let kind = arg::<crate::hermes_config::MemoryKind>(&args, "kind")?;
            let enabled = arg::<bool>(&args, "enabled")?;
            let outcome = crate::hermes_config::set_memory_enabled(kind, enabled)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(outcome)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "apply_claude_plugin_config" => {
            let official = arg::<bool>(&args, "official")?;
            if official {
                crate::claude_plugin::clear_claude_config()
                    .map_err(|e| RpcError::Internal(e.to_string()))?;
            } else {
                crate::claude_plugin::write_claude_config()
                    .map_err(|e| RpcError::Internal(e.to_string()))?;
            }
            Ok(json!(true))
        }
        "apply_claude_onboarding_skip" => {
            let applied = crate::claude_mcp::set_has_completed_onboarding()
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(applied))
        }
        "clear_claude_onboarding_skip" => {
            let cleared = crate::claude_mcp::clear_has_completed_onboarding()
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(cleared))
        }
        "is_portable_mode" => {
            let exe = std::env::current_exe()
                .map_err(|e| RpcError::Internal(format!("获取可执行路径失败: {e}")))?;
            Ok(json!(exe
                .parent()
                .map(|dir| dir.join("portable.ini").is_file())
                .unwrap_or(false)))
        }
        "get_tool_versions" => {
            let tools = optional_arg::<Vec<String>>(&args, "tools")?;
            let wsl = optional_arg::<
                std::collections::HashMap<String, crate::commands::WslShellPreferenceInput>,
            >(&args, "wslShellByTool")?;
            let versions = crate::commands::get_tool_versions(tools, wsl)
                .await
                .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(versions)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "prepare_tool_uninstall" => {
            let tool = arg::<String>(&args, "tool")?;
            let wsl = optional_arg::<
                std::collections::HashMap<String, crate::commands::WslShellPreferenceInput>,
            >(&args, "wslShellByTool")?;
            let candidates = crate::commands::prepare_tool_uninstall(tool, wsl)
                .await
                .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(candidates)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "run_tool_lifecycle_action" => {
            // web-fork: 上游命令需要 AppHandle 推送安装进度事件，相关内部实现
            // (ToolLifecycleCoordinator / 工具安装脚本) 不对 web 模块开放。
            // Web 端不支持静默安装/升级 CLI 工具，返回降级错误让前端提示。
            let _tools = arg::<Vec<String>>(&args, "tools")?;
            let _action = arg::<String>(&args, "action")?;
            let _ = optional_arg::<Value>(&args, "wslShellByTool")?;
            let _ = optional_arg::<Value>(&args, "uninstallPlan")?;
            Err(RpcError::Unsupported(
                "run_tool_lifecycle_action".to_string(),
            ))
        }
        "probe_tool_installations" | "list_tool_installations" => {
            let tools = arg::<Vec<String>>(&args, "tools")?;
            if command == "probe_tool_installations" {
                let native_only: Option<bool> = optional_arg(&args, "nativeOnly")?;
                let install_method: Option<crate::commands::InstallMethod> =
                    optional_arg(&args, "installMethod")?;
                let include_latest: Option<bool> = optional_arg(&args, "includeLatest")?;
                let reports = crate::commands::probe_tool_installations(
                    tools,
                    native_only,
                    install_method,
                    include_latest,
                )
                .await
                .map_err(RpcError::Internal)?;
                Ok(serde_json::to_value(reports)
                    .map_err(|e| RpcError::Internal(e.to_string()))?)
            } else {
                let reports = crate::commands::list_tool_installations(tools)
                    .await
                    .map_err(RpcError::Internal)?;
                Ok(serde_json::to_value(reports)
                    .map_err(|e| RpcError::Internal(e.to_string()))?)
            }
        }
        "get_install_manager_availability" => {
            let methods = arg::<Vec<crate::commands::InstallMethod>>(&args, "methods")?;
            let availability = crate::commands::get_install_manager_availability(methods)
                .await
                .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(availability)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_tool_installation_reports" => {
            let tools = arg::<Vec<String>>(&args, "tools")?;
            let reports = crate::commands::get_tool_installation_reports(tools)
                .await
                .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(reports)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_tool_installation_updates" => {
            let tool = arg::<String>(&args, "tool")?;
            let path: Option<std::path::PathBuf> = optional_arg(&args, "path")?;
            let include_latest: Option<bool> = optional_arg(&args, "includeLatest")?;
            let updates = crate::commands::get_tool_installation_updates(tool, path, include_latest)
                .await
                .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(updates)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_preferred_tool_installation" => {
            let tool = arg::<String>(&args, "tool")?;
            let preferred = crate::commands::get_preferred_tool_installation(tool)
                .await
                .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(preferred)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "set_preferred_tool_installation" => {
            let tool = arg::<String>(&args, "tool")?;
            let path: Option<String> = optional_arg(&args, "path")?;
            let enabled: Option<bool> = optional_arg(&args, "enabled")?;
            let preferred =
                crate::commands::set_preferred_tool_installation(tool, path, enabled)
                    .await
                    .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(preferred)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_official_claude_desktop_installation" => {
            let installation = crate::commands::get_official_claude_desktop_installation().await;
            Ok(serde_json::to_value(installation)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_official_workbuddy_installation" => {
            let edition: Option<crate::workbuddy_config::WorkBuddyEdition> =
                optional_arg(&args, "edition")?;
            let edition = edition.unwrap_or_else(crate::workbuddy_config::current_edition);
            let installation = crate::commands::get_official_workbuddy_installation(edition).await;
            Ok(serde_json::to_value(installation)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "set_app_managed" => {
            let app = arg::<String>(&args, "app")?;
            let managed = arg::<bool>(&args, "managed")?;
            let change = crate::commands::set_app_managed_inner(&ctx.state, app, managed)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(change)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "set_feature_enabled" => {
            let feature = arg::<String>(&args, "feature")?;
            let enabled = arg::<bool>(&args, "enabled")?;
            let changed = crate::commands::set_feature_enabled_inner(&ctx.state, feature, enabled)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(changed))
        }
        "complete_initial_setup" => {
            let apps = optional_arg::<Vec<String>>(&args, "apps")?;
            let disabled_features = arg::<Vec<String>>(&args, "disabledFeatures")?;
            let changed = crate::commands::complete_initial_setup_inner(
                &ctx.state,
                apps,
                disabled_features,
            )
            .await
            .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(changed))
        }
        "get_apps_in_use" => {
            let db = ctx.state.db.clone();
            let ids = tokio::task::spawn_blocking(move || crate::commands::apps_in_use(&db))
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(ids))
        }
        "set_stepcode_default_model" => {
            let provider_id = arg::<String>(&args, "providerId")?;
            let model_id = optional_arg::<String>(&args, "modelId")?;
            let state = ctx.state.clone();
            tokio::task::spawn_blocking(move || {
                crate::services::ProviderService::set_stepcode_default_model(
                    &state,
                    &provider_id,
                    model_id.as_deref(),
                )
            })
            .await
            .map_err(|e| RpcError::Internal(e.to_string()))?
            .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(true))
        }
        "stepcode_account_live" => {
            let summary = ctx
                .stepcode_accounts
                .live_summary()
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(summary)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "stepcode_account_import_current" => {
            let account = ctx
                .stepcode_accounts
                .import_current()
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            let current = Some(account.id.clone());
            Ok(serde_json::to_value(crate::commands::map_stepcode_account(
                account,
                current.as_deref(),
            ))
            .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "stepcode_account_switch_provider" => {
            let provider_id = arg::<String>(&args, "providerId")?;
            crate::scope::require_enabled(&AppType::StepCode)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            let _guard = ctx
                .state
                .proxy_service
                .lock_switch_for_app(AppType::StepCode.as_str())
                .await;
            let provider = ctx
                .state
                .db
                .get_provider_by_id(&provider_id, &AppType::StepCode)
                .map_err(|e| RpcError::Internal(e.to_string()))?
                .ok_or_else(|| RpcError::BadRequest(format!("供应商 {provider_id} 不存在")))?;
            if !crate::stepcode_config::is_official_provider(&provider) {
                return Err(RpcError::BadRequest("这张卡不是 Step Code 官方登录卡".into()));
            }
            let account_id = crate::stepcode_config::official_account_id(&provider)
                .ok_or_else(|| {
                    RpcError::BadRequest(
                        "这张卡未绑定 Step Plan 账号，请在授权中心管理账号".into(),
                    )
                })?;
            ctx.stepcode_accounts
                .switch_to(&account_id)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(account_id))
        }
        "stepcode_account_quota" => {
            let account_id = arg::<String>(&args, "accountId")?;
            let force = optional_arg::<bool>(&args, "force")?.unwrap_or(false);
            let quota = ctx
                .stepcode_accounts
                .quota(&account_id, force)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(quota)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "webdav_test_connection" => {
            let mut settings =
                arg::<crate::settings::WebDavSyncSettings>(&args, "settings")?;
            let preserve = args
                .get("preserveEmptyPassword")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if preserve && settings.password.is_empty() {
                if let Some(existing) = crate::settings::get_webdav_sync_settings() {
                    settings.password = existing.password;
                }
            }
            crate::services::webdav_sync::check_connection(&settings)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!({ "success": true, "message": "WebDAV connection ok" }))
        }
        "webdav_sync_upload" => {
            let mut settings = crate::settings::get_webdav_sync_settings()
                .ok_or_else(|| RpcError::BadRequest("未配置 WebDAV 同步".into()))?;
            if !settings.enabled {
                return Err(RpcError::BadRequest("WebDAV 同步未启用".into()));
            }
            let db = ctx.state.db.clone();
            let result = crate::services::sync_protocol::run_with_sync_lock(
                // web-fork: manual upload from the UI may confirm plaintext overwrite in the dialog; conservative default
                crate::services::webdav_sync::upload(&db, &mut settings, false),
            )
            .await;
            match result {
                Ok(value) => Ok(value),
                Err(error) => {
                    persist_webdav_error(&mut settings, &error);
                    Err(RpcError::Internal(error.to_string()))
                }
            }
        }
        "webdav_sync_download" => {
            let mut settings = crate::settings::get_webdav_sync_settings()
                .ok_or_else(|| RpcError::BadRequest("未配置 WebDAV 同步".into()))?;
            if !settings.enabled {
                return Err(RpcError::BadRequest("WebDAV 同步未启用".into()));
            }
            let db = ctx.state.db.clone();
            let result = crate::services::sync_protocol::run_with_sync_lock(
                crate::services::webdav_sync::download(&db, &mut settings),
            )
            .await;
            match result {
                Ok(value) => Ok(value),
                Err(error) => {
                    persist_webdav_error(&mut settings, &error);
                    Err(RpcError::Internal(error.to_string()))
                }
            }
        }
        "webdav_sync_save_settings" => {
            let incoming =
                arg::<crate::settings::WebDavSyncSettings>(&args, "settings")?;
            let password_touched = args
                .get("passwordTouched")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let existing = crate::settings::get_webdav_sync_settings();
            let mut sync_settings = incoming;
            if !password_touched && sync_settings.password.is_empty() {
                if let Some(existing) = existing.clone() {
                    sync_settings.password = existing.password;
                }
            }
            if let Some(existing) = existing {
                sync_settings.status = existing.status;
            }
            sync_settings.normalize();
            sync_settings
                .validate()
                .map_err(|e| RpcError::BadRequest(e.to_string()))?;
            crate::settings::set_webdav_sync_settings(Some(sync_settings))
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!({ "success": true }))
        }
        "webdav_sync_fetch_remote_info" => {
            let settings = crate::settings::get_webdav_sync_settings()
                .ok_or_else(|| RpcError::BadRequest("未配置 WebDAV 同步".into()))?;
            if !settings.enabled {
                return Err(RpcError::BadRequest("WebDAV 同步未启用".into()));
            }
            let info = crate::services::webdav_sync::fetch_remote_info(&settings)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(info.unwrap_or(json!({ "empty": true })))
        }
        "s3_test_connection" => {
            let mut settings = arg::<crate::settings::S3SyncSettings>(&args, "settings")?;
            let preserve = args
                .get("preserveEmptyPassword")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if preserve && settings.secret_access_key.is_empty() {
                if let Some(existing) = crate::settings::get_s3_sync_settings() {
                    settings.secret_access_key = existing.secret_access_key;
                }
            }
            crate::services::s3_sync::check_connection(&settings)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!({ "success": true, "message": "S3 connection ok" }))
        }
        "s3_sync_upload" => {
            let mut settings = crate::settings::get_s3_sync_settings()
                .ok_or_else(|| RpcError::BadRequest("未配置 S3 同步".into()))?;
            if !settings.enabled {
                return Err(RpcError::BadRequest("S3 同步未启用".into()));
            }
            let db = ctx.state.db.clone();
            let result = crate::services::sync_protocol::run_with_sync_lock(
                crate::services::s3_sync::upload(&db, &mut settings, false),
            )
            .await;
            match result {
                Ok(value) => Ok(value),
                Err(error) => {
                    persist_s3_error(&mut settings, &error);
                    Err(RpcError::Internal(error.to_string()))
                }
            }
        }
        "s3_sync_download" => {
            let mut settings = crate::settings::get_s3_sync_settings()
                .ok_or_else(|| RpcError::BadRequest("未配置 S3 同步".into()))?;
            if !settings.enabled {
                return Err(RpcError::BadRequest("S3 同步未启用".into()));
            }
            let db = ctx.state.db.clone();
            let result = crate::services::sync_protocol::run_with_sync_lock(
                crate::services::s3_sync::download(&db, &mut settings),
            )
            .await;
            match result {
                Ok(value) => Ok(value),
                Err(error) => {
                    persist_s3_error(&mut settings, &error);
                    Err(RpcError::Internal(error.to_string()))
                }
            }
        }
        "s3_sync_save_settings" => {
            let incoming = arg::<crate::settings::S3SyncSettings>(&args, "settings")?;
            let password_touched = args
                .get("passwordTouched")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let existing = crate::settings::get_s3_sync_settings();
            let mut sync_settings = incoming;
            if !password_touched && sync_settings.secret_access_key.is_empty() {
                if let Some(existing) = existing.clone() {
                    sync_settings.secret_access_key = existing.secret_access_key;
                }
            }
            if let Some(existing) = existing {
                sync_settings.status = existing.status;
            }
            sync_settings.normalize();
            sync_settings
                .validate()
                .map_err(|e| RpcError::BadRequest(e.to_string()))?;
            crate::settings::set_s3_sync_settings(Some(sync_settings))
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!({ "success": true }))
        }
        "s3_sync_fetch_remote_info" => {
            let settings = crate::settings::get_s3_sync_settings()
                .ok_or_else(|| RpcError::BadRequest("未配置 S3 同步".into()))?;
            if !settings.enabled {
                return Err(RpcError::BadRequest("S3 同步未启用".into()));
            }
            let info = crate::services::s3_sync::fetch_remote_info(&settings)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(info.unwrap_or(json!({ "empty": true })))
        }
        "set_proxy_stack_member" => {
            let app_str = arg::<String>(&args, "appType")?;
            let provider_id = arg::<String>(&args, "providerId")?;
            let enabled = arg::<bool>(&args, "enabled")?;
            let app = require_mode_app(&app_str)?;
            let result = crate::mode::controller::set_stack_member(
                &ctx.state,
                &app,
                &provider_id,
                enabled,
            )
            .await;
            match result {
                Ok(hint) => {
                    ctx.events.publish(
                        "provider-switched",
                        json!({ "appType": app_str, "providerId": provider_id }),
                    );
                    Ok(json!(hint))
                }
                Err(error) => Err(RpcError::Internal(error.message)),
            }
        }
        "set_proxy_stack_role_bindings" => {
            let app_str = arg::<String>(&args, "appType")?;
            let bindings = arg::<crate::mode::state::StackRoleBindings>(&args, "bindings")?;
            let app = require_proxy_app(&app_str)?;
            crate::mode::controller::set_stack_role_bindings(&ctx.state, &app, bindings)
                .await
                .map_err(|error| RpcError::Internal(error.message))?;
            Ok(Value::Null)
        }
        "stream_check_provider" => {
            let app_str = arg::<String>(&args, "appType")?;
            let provider_id = arg::<String>(&args, "providerId")?;
            let app_ty = app_type(&app_str)?;
            let providers = ctx
                .state
                .db
                .get_all_providers(&app_ty)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            let provider = providers.get(&provider_id).ok_or_else(|| {
                RpcError::BadRequest(format!("供应商 {provider_id} 不存在"))
            })?;
            let is_copilot = provider
                .meta
                .as_ref()
                .and_then(|meta| meta.provider_type.as_deref())
                == Some("github_copilot")
                || provider
                    .settings_config
                    .pointer("/env/ANTHROPIC_BASE_URL")
                    .and_then(Value::as_str)
                    .map(|url| url.contains("githubcopilot.com"))
                    .unwrap_or(false);
            let is_full_url = provider
                .meta
                .as_ref()
                .and_then(|meta| meta.is_full_url)
                .unwrap_or(false);
            let base_url_override = if is_copilot && !is_full_url {
                let manager = ctx.copilot.read().await;
                let account_id = provider
                    .meta
                    .as_ref()
                    .and_then(|meta| meta.managed_account_id_for("github_copilot"));
                Some(match account_id.as_deref() {
                    Some(id) => manager.get_api_endpoint(id).await,
                    None => manager.get_default_api_endpoint().await,
                })
            } else {
                None
            };
            let result = crate::services::stream_check::StreamCheckService::check_with_retry(
                &app_ty,
                provider,
                &crate::services::stream_check::StreamCheckConfig::default(),
                base_url_override,
            )
            .await?;
            Ok(serde_json::to_value(result)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "import_claude_desktop_providers_from_claude" => {
            let claude_providers = ctx
                .state
                .db
                .get_all_providers(&AppType::Claude)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            let existing_ids = ctx
                .state
                .db
                .get_provider_ids(&AppType::ClaudeDesktop)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            let mut imported = 0usize;
            for provider in claude_providers.values() {
                if existing_ids.contains(&provider.id) {
                    continue;
                }
                let mut desktop_provider = provider.clone();
                desktop_provider.in_failover_queue = false;
                let meta = desktop_provider.meta.get_or_insert_with(Default::default);
                if crate::claude_desktop_config::is_compatible_direct_provider(provider)
                    && crate::commands::claude_provider_models_are_claude_safe(provider)
                {
                    meta.claude_desktop_mode = Some(crate::provider::ClaudeDesktopMode::Direct);
                } else if let Some(routes) =
                    crate::commands::suggested_claude_desktop_routes(provider)
                {
                    meta.claude_desktop_mode =
                        Some(crate::provider::ClaudeDesktopMode::Proxy);
                    meta.claude_desktop_model_routes = routes;
                } else {
                    continue;
                }
                ctx.state
                    .db
                    .save_provider(&AppType::ClaudeDesktop, &desktop_provider)
                    .map_err(|e| RpcError::Internal(e.to_string()))?;
                imported += 1;
            }
            let _ = ctx.state.db.ensure_official_seed_by_id(
                crate::database::CLAUDE_DESKTOP_OFFICIAL_PROVIDER_ID,
                AppType::ClaudeDesktop,
            );
            Ok(json!(imported))
        }
        "get_migration_result" => Ok(json!(crate::init_status::take_migration_success())),
        "get_skills_migration_result" => {
            Ok(serde_json::to_value(crate::init_status::take_skills_migration_result())
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "discover_repo_skills" => {
            let owner = arg::<String>(&args, "owner")?;
            let name = arg::<String>(&args, "name")?;
            let repos = ctx.state.db.get_skill_repos()?;
            let result = match repos
                .into_iter()
                .find(|repo| repo.owner == owner && repo.name == name)
            {
                Some(repo) => ctx.skills.discover_repo(&repo).await,
                None => Default::default(),
            };
            Ok(serde_json::to_value(result)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "agy_account_is_running" => {
            // web-fork: upstream removed the process-scan API in 402d8ec3; no frontend caller ships the command.
            Ok(json!(false))
        }
        "agy_account_quota" => {
            let account_id = arg::<String>(&args, "accountId")?;
            let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
            let quota = crate::commands::agy_quota(
                &ctx.agy,
                Some(&account_id),
                QUOTA_REUSE_INTERACTIVE,
                force,
            )
            .await?;
            Ok(serde_json::to_value(quota)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        // web-fork: v4.0.47 new account/sync commands, ported from Tauri commands
        "agy_account_last_quota" => {
            let account_id = arg::<String>(&args, "accountId")?;
            Ok(serde_json::to_value(ctx.agy.last_quota(&account_id).await)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "agy_account_import_current" => {
            let account = ctx
                .agy
                .import_current()
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            let current = Some(account.id.clone());
            Ok(serde_json::to_value(crate::commands::map_agy_account(
                account,
                current.as_deref(),
            ))
            .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "agy_account_open_login_terminal" => {
            let exit_file = ctx.agy.renew_login_exit_file().await;
            crate::commands::open_agy_login_terminal(exit_file)
                .await
                .map_err(RpcError::BadRequest)?;
            Ok(json!(null))
        }
        "agy_account_open_desktop" => {
            crate::commands::open_agy_desktop()
                .await
                .map_err(RpcError::BadRequest)?;
            Ok(json!(null))
        }
        "get_agy_desktop_status" => {
            let status = tokio::task::spawn_blocking(crate::agy_config::desktop_status)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(status).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "codebuddy_account_live" => {
            let summary = ctx
                .codebuddy_accounts
                .live_summary()
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(summary).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "codebuddy_account_import_current" => {
            let account = ctx
                .codebuddy_accounts
                .import_current()
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            let current = Some(account.id.clone());
            Ok(serde_json::to_value(crate::commands::map_codebuddy_account(
                account,
                current.as_deref(),
            ))
            .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "codebuddy_account_open_login_terminal" => {
            crate::commands::open_codebuddy_login_terminal()
                .await
                .map_err(RpcError::BadRequest)?;
            Ok(json!(null))
        }
        "codebuddy_account_switch_provider" => {
            let provider_id = arg::<String>(&args, "providerId")?;
            let provider = ctx
                .state
                .db
                .get_provider_by_id(&provider_id, &AppType::Codebuddy)
                .map_err(|e| RpcError::Internal(e.to_string()))?
                .ok_or_else(|| RpcError::BadRequest(format!("供应商 {provider_id} 不存在")))?;
            if !crate::codebuddy_config::is_official_provider(&provider) {
                return Err(RpcError::BadRequest("这张卡不是 CodeBuddy 官方登录卡".into()));
            }
            let account_id = crate::codebuddy_config::official_account_id(&provider)
                .ok_or_else(|| RpcError::BadRequest("这张卡还没有选择 CodeBuddy 账号，请编辑卡片选择一个".into()))?;
            ctx.codebuddy_accounts
                .switch_to(&account_id)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(account_id))
        }
        "codebuddy_account_quota" => {
            let account_id = arg::<String>(&args, "accountId")?;
            let lang = args.get("lang").and_then(|v| v.as_str()).unwrap_or("zh");
            let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
            let quota = ctx
                .codebuddy_accounts
                .quota(&account_id, lang, force)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(quota).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_copilot_vscode_targets" => {
            let targets =
                tokio::task::spawn_blocking(crate::copilot_vscode::discover_vscode_targets)
                    .await
                    .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(targets))
        }
        "get_copilot_vscode_sync_status" => {
            let status = tokio::task::spawn_blocking(crate::copilot_config::vscode_sync_status)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(status).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "sync_copilot_vscode" => {
            tokio::task::spawn_blocking(crate::copilot_config::sync_vscode)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(null))
        }
        "import_zcode_providers_from_live" => {
            let count = crate::services::provider::import_zcode_providers_from_live(&ctx.state)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(count))
        }
        "get_zcode_live_provider_ids" => {
            let providers = crate::zcode_config::get_providers()
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(providers.keys().cloned().collect::<Vec<_>>()))
        }
        // web-fork: v4.0.49 Qoder account suite + agy paste ported from Tauri commands
        "agy_account_submit_paste" => {
            let flow_id = arg::<String>(&args, "flowId")?;
            let value = arg::<String>(&args, "value")?;
            ctx.agy
                .submit_paste(&flow_id, &value)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(null))
        }
        "get_qoder_auth_status" => {
            let status = crate::commands::account_status(crate::qoder_config::current_edition()).await;
            Ok(serde_json::to_value(status.map_err(|e| RpcError::Internal(e.to_string()))?)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "start_qoder_login" => {
            let account_id = optional_arg::<String>(&args, "accountId")?;
            let id = crate::commands::start_qoder_login_web(&ctx.qoder_auth, account_id).await?;
            Ok(json!(id))
        }
        "poll_qoder_login" => {
            let flow_id = arg::<String>(&args, "flowId")?;
            let progress = crate::commands::poll_qoder_login_web(&ctx.qoder_auth, &flow_id).await?;
            Ok(serde_json::to_value(progress).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "cancel_qoder_login" => {
            let flow_id = arg::<String>(&args, "flowId")?;
            crate::commands::cancel_qoder_login_web(&ctx.qoder_auth, &flow_id).await?;
            Ok(json!(null))
        }
        "import_current_qoder_account" => {
            let status = crate::commands::import_current_qoder_account_web(&ctx.qoder_auth).await?;
            Ok(serde_json::to_value(status).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "use_qoder_account" => {
            let account_id = arg::<String>(&args, "accountId")?;
            let status = crate::commands::use_qoder_account_web(&ctx.qoder_auth, &account_id).await?;
            Ok(serde_json::to_value(status).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "delete_qoder_account" => {
            let account_id = arg::<String>(&args, "accountId")?;
            let status = crate::commands::delete_qoder_account_web(&ctx.qoder_auth, &ctx.state, &account_id).await?;
            Ok(serde_json::to_value(status).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "set_qoder_default_model" => {
            let provider_id = arg::<String>(&args, "providerId")?;
            let model = optional_arg::<String>(&args, "model")?;
            crate::services::provider::ProviderService::set_qoder_default(
                &ctx.state,
                &provider_id,
                model.as_deref(),
            )
            .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(null))
        }
        // web-fork: v4.0.50 desktop/gateway detection commands
        "is_desktop_app_installed" => {
            let app = arg::<String>(&args, "app")?;
            let workbuddy_edition: Option<crate::workbuddy_config::WorkBuddyEdition> =
                optional_arg(&args, "workbuddyEdition")?;
            let installed = match app_type(&app)? {
                AppType::WorkBuddy => {
                    let edition = workbuddy_edition
                        .unwrap_or_else(crate::workbuddy_config::current_edition);
                    tokio::task::spawn_blocking(move || {
                        crate::workbuddy_config::is_app_installed(edition)
                    })
                    .await
                    .map_err(|e| RpcError::Internal(e.to_string()))?
                }
                AppType::ZCode => tokio::task::spawn_blocking(|| {
                    crate::desktop_app::is_installed("ZCode")
                })
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?,
                other => {
                    return Err(RpcError::BadRequest(format!(
                        "{} 不支持桌面应用检测",
                        other.as_str()
                    )))
                }
            };
            Ok(json!(installed))
        }
        "get_dsh_desktop_status" => {
            let status = tokio::task::spawn_blocking(crate::dsh_config::desktop_status)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(status).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_opencode_desktop_status" => {
            let status = tokio::task::spawn_blocking(crate::opencode_config::desktop_status)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(status).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        // web-fork: v4.0.65 Grok Build Desktop suite + usage export support
        "get_grokbuild_desktop_status" => {
            let status = tokio::task::spawn_blocking(crate::grok_desktop::desktop_status)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(status).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_grok_desktop_usage_status" => {
            let status = tokio::task::spawn_blocking(crate::grok_desktop_usage::status)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(status).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "set_grok_desktop_usage_enabled" => {
            let enabled = arg::<bool>(&args, "enabled")?;
            tokio::task::spawn_blocking(move || crate::grok_desktop_usage::set_enabled(enabled))
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(null))
        }
        "grokbuild_desktop_account_live_state" => {
            let manager = ctx.grokbuild_desktop_accounts.clone();
            let state = tokio::task::spawn_blocking(move || manager.live_state())
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(state).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "grokbuild_desktop_account_import_current" => {
            let manager = ctx.grokbuild_desktop_accounts.clone();
            let result = tokio::task::spawn_blocking(move || -> Result<crate::commands::GrokBuildDesktopImportResult, String> {
                let outcome = manager.import_current().map_err(|e| e.to_string())?;
                let current = manager.status().map_err(|e| e.to_string())?.current_account_id;
                Ok(crate::commands::GrokBuildDesktopImportResult {
                    account: crate::commands::map_grokbuild_desktop_account(
                        outcome.account,
                        current.as_deref(),
                    ),
                    created: outcome.created,
                })
            })
            .await
            .map_err(|e| RpcError::Internal(e.to_string()))?
            .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(result).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "grokbuild_desktop_account_prepare_new_login" => {
            let manager = ctx.grokbuild_desktop_accounts.clone();
            let account = tokio::task::spawn_blocking(move || -> Result<Option<crate::commands::ManagedAuthAccount>, String> {
                let captured = manager.prepare_new_login().map_err(|e| e.to_string())?;
                Ok(captured.map(|account| {
                    crate::commands::map_grokbuild_desktop_account(account, None)
                }))
            })
            .await
            .map_err(|e| RpcError::Internal(e.to_string()))?
            .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(account).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "grokbuild_desktop_account_open_app" => {
            crate::commands::grokbuild_desktop_account_open_app()
                .await
                .map_err(RpcError::BadRequest)?;
            Ok(json!(null))
        }
        "retry_grok_desktop_sync" => {
            let state = ctx.state.clone();
            let manager = ctx.grokbuild_desktop_accounts.clone();
            let events = ctx.events.clone();
            let synced = tokio::task::spawn_blocking(move || -> Result<bool, String> {
                let card = crate::commands::grok_card_in_use(&state)
                    .filter(|card| crate::services::grokbuild_desktop_account::follows_card(card));
                let Some(card) = card else {
                    return Ok(false);
                };
                let notice = crate::services::grokbuild_desktop_account::sync_after_switch(
                    &card,
                    &manager,
                );
                let ok = notice.is_none();
                if let Some(notice) = notice {
                    events.publish("grokbuild-desktop-sync", notice);
                }
                Ok(ok)
            })
            .await
            .map_err(|e| RpcError::Internal(e.to_string()))?
            .map_err(RpcError::Internal)?;
            Ok(json!(synced))
        }
        "get_desktop_app_status" => {
            let app = arg::<String>(&args, "app")?;
            let force_refresh = optional_arg::<bool>(&args, "forceRefresh")?.unwrap_or(false);
            let desktop_apps = ctx.desktop_apps.clone();
            let status = tokio::task::spawn_blocking(move || desktop_apps.status(&app, force_refresh))
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?
                .map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(status).map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "restart_desktop_app" => {
            let app = arg::<String>(&args, "app")?;
            let desktop_apps = ctx.desktop_apps.clone();
            tokio::task::spawn_blocking(move || desktop_apps.restart(&app))
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?
                .map_err(RpcError::Internal)?;
            Ok(Value::Null)
        }
        "get_agy_admin_gateway_path" => {
            let path = tokio::task::spawn_blocking(crate::agy_config::admin_gateway_path)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(path.map(|p| p.to_string_lossy().into_owned())))
        }
        "claude_account_submit_paste" => {
            let flow_id = arg::<String>(&args, "flowId")?;
            let pasted = arg::<String>(&args, "pasted")?;
            ctx.claude_accounts
                .submit_paste(&flow_id, &pasted)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!(null))
        }
        "get_claude_account_quota" => {
            let account_id = arg::<String>(&args, "accountId")?.trim().to_string();
            let quota = crate::services::subscription::get_claude_account_quota(
                ctx.config_dir.clone(),
                account_id.clone(),
            )
            .await;
            if let Ok(value) = &quota {
                ctx.state
                    .usage_cache
                    .put_claude_account(account_id, value.quota.clone());
            }
            let quota = quota.map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(quota)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_claude_default_plan" => {
            let plan = tokio::task::spawn_blocking(
                crate::services::subscription::read_claude_default_plan,
            )
            .await
            .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(plan)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "get_claude_login_switch" => {
            let status = crate::commands::get_claude_login_switch().await?;
            Ok(serde_json::to_value(status)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "dsh_account_status" => {
            let remote = args.get("remote").and_then(|v| v.as_bool()).unwrap_or(false);
            Ok(serde_json::to_value(crate::services::dsh_account::status(remote).await?)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "dsh_account_sign_out" => {
            crate::services::dsh_account::sign_out().await?;
            Ok(json!(null))
        }
        "dsh_account_login_start" => Ok(serde_json::to_value(
            crate::services::dsh_account::start_login().await?,
        )
        .map_err(|e| RpcError::Internal(e.to_string()))?),
        "dsh_account_login_poll" => {
            let flow_id = arg::<String>(&args, "flowId")?;
            let done = crate::services::dsh_account::poll_login(&flow_id)?;
            Ok(json!(done))
        }
        "dsh_account_login_cancel" => {
            let flow_id = arg::<String>(&args, "flowId")?;
            crate::services::dsh_account::cancel_login(&flow_id);
            Ok(json!(null))
        }
        "kimi_oauth_status" => {
            let identify = args.get("identify").and_then(|v| v.as_bool()).unwrap_or(true);
            Ok(serde_json::to_value(ctx.kimi.status(identify).await?)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "kimi_oauth_start" => {
            let region = arg::<crate::services::kimi_oauth::KimiRegion>(&args, "region")?;
            let account_id = optional_arg::<String>(&args, "accountId")?;
            let start = ctx.kimi.start(region, account_id).await?;
            Ok(serde_json::to_value(start)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "kimi_oauth_poll" => {
            let flow_id = arg::<String>(&args, "flowId")?;
            let result = ctx.kimi.poll(&flow_id).await?;
            Ok(serde_json::to_value(result)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "kimi_oauth_cancel" => {
            let flow_id = arg::<String>(&args, "flowId")?;
            Ok(json!(ctx.kimi.cancel(&flow_id).await))
        }
        "kimi_oauth_remove" => {
            let account_id = arg::<String>(&args, "accountId")?;
            let _guard = ctx
                .state
                .proxy_service
                .lock_switch_for_app("kimi")
                .await;
            let db = ctx.state.db.clone();
            let id = account_id.clone();
            ctx.kimi
                .remove(&account_id, move || {
                    db.delete_provider(&crate::app_config::AppType::Kimi, &id)?;
                    Ok(())
                })
                .await?;
            Ok(json!(null))
        }
        "kimi_oauth_quota" => {
            let account_id = arg::<String>(&args, "accountId")?;
            let quota = ctx.kimi.quota(&account_id).await?;
            Ok(serde_json::to_value(quota)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "kimi_oauth_models" => {
            let account_id = arg::<String>(&args, "accountId")?;
            let models = ctx.kimi.models(&account_id).await?;
            Ok(serde_json::to_value(models)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "kimi_oauth_use_account" => {
            let account_id = arg::<String>(&args, "accountId")?;
            ctx.kimi.use_account(&account_id).await?;
            Ok(json!(null))
        }
        "get_agy_models" => {
            let api_key = optional_arg::<String>(&args, "apiKey")?;
            let base_url = optional_arg::<String>(&args, "baseUrl")?;
            let models = crate::commands::get_agy_models(api_key, base_url).await?;
            Ok(serde_json::to_value(models)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "webdav_sync_clear_settings" => {
            crate::commands::webdav_sync_clear_settings().await?;
            Ok(json!({ "success": true }))
        }
        "queryProviderUsage" => {
            let provider_id = arg::<String>(&args, "providerId")?;
            let app = arg::<String>(&args, "app")?;
            let app_ty = app_type(&app)?;
            let copilot = crate::commands::CopilotAuthState(ctx.copilot.clone());
            let xai = crate::commands::XaiOAuthState(ctx.xai.clone());
            let result = crate::commands::query_provider_usage_inner(
                &ctx.state,
                &copilot,
                &xai,
                app_ty.clone(),
                &provider_id,
            )
            .await;
            if let Ok(snapshot) = &result {
                ctx.state.usage_cache.put_script(
                    app_ty.clone(),
                    provider_id.clone(),
                    snapshot.clone(),
                );
                ctx.events.publish(
                    "usage-cache-updated",
                    json!({
                        "kind": "script",
                        "appType": app_ty.as_str(),
                        "providerId": provider_id,
                        "data": snapshot,
                    }),
                );
            }
            let result = result.map_err(RpcError::Internal)?;
            Ok(serde_json::to_value(result)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        "testUsageScript" => {
            let provider_id = arg::<String>(&args, "providerId")?;
            let app = arg::<String>(&args, "app")?;
            let script_code = arg::<String>(&args, "scriptCode")?;
            let timeout = args.get("timeout").and_then(Value::as_u64);
            let api_key = optional_arg::<String>(&args, "apiKey")?;
            let base_url = optional_arg::<String>(&args, "baseUrl")?;
            let access_token = optional_arg::<String>(&args, "accessToken")?;
            let user_id = optional_arg::<String>(&args, "userId")?;
            let template_type = optional_arg::<String>(&args, "templateType")?;
            let result = crate::services::ProviderService::test_usage_script(
                &ctx.state,
                app_type(&app)?,
                &provider_id,
                &script_code,
                timeout.unwrap_or(10),
                api_key.as_deref(),
                base_url.as_deref(),
                access_token.as_deref(),
                user_id.as_deref(),
                template_type.as_deref(),
            )
            .await
            .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(serde_json::to_value(result)
                .map_err(|e| RpcError::Internal(e.to_string()))?)
        }
        other => Err(RpcError::Unsupported(other.to_string())),
    }
}

fn persist_webdav_error(
    settings: &mut crate::settings::WebDavSyncSettings,
    error: &AppError,
) {
    settings.status.last_error = Some(error.to_string());
    settings.status.last_error_source = Some("manual".to_string());
    let _ = crate::settings::update_webdav_sync_status(settings.status.clone());
}

fn persist_s3_error(settings: &mut crate::settings::S3SyncSettings, error: &AppError) {
    settings.status.last_error = Some(error.to_string());
    settings.status.last_error_source = Some("manual".to_string());
    let _ = crate::settings::update_s3_sync_status(settings.status.clone());
}

const AUTH_COPILOT: &str = "github_copilot";
const AUTH_CODEX: &str = "codex_oauth";
const AUTH_XAI: &str = "xai_oauth";
const AUTH_AGY: &str = "agy_oauth";
const AUTH_CLAUDE: &str = "claude_official";
const AUTH_STEPCODE: &str = "stepcode_oauth";
const AUTH_GROKBUILD_DESKTOP: &str = "grokbuild_desktop_account";

fn ensure_auth_provider(provider: &str) -> Result<(), RpcError> {
    match provider {
        AUTH_COPILOT | AUTH_CODEX | AUTH_XAI | AUTH_AGY | AUTH_CLAUDE | AUTH_STEPCODE
        | AUTH_GROKBUILD_DESKTOP => Ok(()),
        other => Err(RpcError::BadRequest(format!(
            "不支持的认证提供方: {other}"
        ))),
    }
}

fn account_value(account: crate::commands::ManagedAuthAccount) -> Result<Value, RpcError> {
    serde_json::to_value(account).map_err(|e| RpcError::Internal(e.to_string()))
}

async fn auth_snapshot(
    ctx: &WebCtx,
    provider: &str,
) -> Result<(bool, Option<String>, Option<String>, Vec<Value>), RpcError> {
    match provider {
        AUTH_COPILOT => {
            let manager = ctx.copilot.read().await;
            let status = manager.get_status().await;
            let default_id = status.default_account_id.clone();
            let accounts = status
                .accounts
                .into_iter()
                .map(|account| {
                    account_value(crate::commands::map_account(
                        provider,
                        account,
                        default_id.as_deref(),
                    ))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok((
                status.authenticated,
                default_id,
                status.migration_error,
                accounts,
            ))
        }
        AUTH_CODEX => {
            let status = ctx.state.codex_oauth_manager.get_status().await;
            let default_id = status.default_account_id.clone();
            let accounts = status
                .accounts
                .into_iter()
                .map(|account| {
                    account_value(crate::commands::map_account(
                        provider,
                        account,
                        default_id.as_deref(),
                    ))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok((status.authenticated, default_id, None, accounts))
        }
        AUTH_XAI => {
            let manager = ctx.xai.read().await;
            let status = manager.get_status().await;
            let default_id = status.default_account_id.clone();
            let accounts = status
                .accounts
                .into_iter()
                .map(|account| {
                    account_value(crate::commands::map_xai_account(
                        account,
                        default_id.as_deref(),
                    ))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok((status.authenticated, default_id, None, accounts))
        }
        AUTH_AGY => {
            let status = ctx
                .agy
                .status()
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            let current = status.current_account_id.clone();
            let accounts = status
                .accounts
                .into_iter()
                .map(|account| {
                    account_value(crate::commands::map_agy_account(
                        account,
                        current.as_deref(),
                    ))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok((!accounts.is_empty(), current, None, accounts))
        }
        AUTH_CLAUDE => {
            let accounts = ctx
                .claude_accounts
                .list()
                .await
                .into_iter()
                .map(|account| account_value(crate::commands::map_claude_account(account)))
                .collect::<Result<Vec<_>, _>>()?;
            Ok((!accounts.is_empty(), None, None, accounts))
        }
        AUTH_STEPCODE => {
            let status = ctx
                .stepcode_accounts
                .status()
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            let current = status.current_account_id;
            let accounts = status
                .accounts
                .into_iter()
                .map(|account| {
                    account_value(crate::commands::map_stepcode_account(
                        account,
                        current.as_deref(),
                    ))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok((!accounts.is_empty(), current, None, accounts))
        }
        AUTH_GROKBUILD_DESKTOP => {
            let manager = ctx.grokbuild_desktop_accounts.clone();
            let status = tokio::task::spawn_blocking(move || manager.status())
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            let current = status.current_account_id;
            let accounts = status
                .accounts
                .into_iter()
                .map(|account| {
                    account_value(crate::commands::map_grokbuild_desktop_account(
                        account,
                        current.as_deref(),
                    ))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok((!accounts.is_empty(), current, None, accounts))
        }
        _ => Err(RpcError::BadRequest("不支持的认证提供方".into())),
    }
}

async fn import_deeplink_unified(
    ctx: &WebCtx,
    request: crate::deeplink::DeepLinkImportRequest,
) -> Result<Value, RpcError> {
    use crate::deeplink::{
        import_mcp_from_deeplink, import_prompt_from_deeplink, import_provider_from_deeplink,
        import_skill_from_deeplink,
    };

    match request.resource.as_str() {
        "provider" => {
            let imported = import_provider_from_deeplink(&ctx.state, request)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!({
                "type": "provider",
                "id": imported.id,
                "activationError": imported.activation_error,
            }))
        }
        "prompt" => {
            let imported = import_prompt_from_deeplink(&ctx.state, request)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!({
                "type": "prompt",
                "id": imported.id,
                "activationError": imported.activation_error,
            }))
        }
        "mcp" => {
            let result = import_mcp_from_deeplink(&ctx.state, request)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!({
                "type": "mcp",
                "importedCount": result.imported_count,
                "importedIds": result.imported_ids,
                "failed": result.failed,
            }))
        }
        "skill" => {
            let skill_key = import_skill_from_deeplink(&ctx.state, request)
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            Ok(json!({ "type": "skill", "key": skill_key }))
        }
        other => Err(RpcError::BadRequest(format!(
            "不支持的深链接资源类型: {other}"
        ))),
    }
}

fn publish_profile_events(ctx: &WebCtx, profile_id: &str, scope: ProfileScope) {
    for app_type in scope.apps() {
        let app_str = app_type.as_str();
        let (_, auto_failover_enabled) = ctx.state.db.get_proxy_flags_sync(app_type);
        let proxy_enabled = crate::mode::current::is_proxy(app_type);
        let provider_id = crate::mode::current::provider_for(
            &ctx.state.db,
            app_type,
            crate::mode::current::Purpose::InUse,
        )
        .ok()
        .flatten()
        .unwrap_or_default();
        ctx.events.publish(
            "provider-switched",
            json!({
                "appType": app_str,
                "proxyEnabled": proxy_enabled,
                "autoFailoverEnabled": auto_failover_enabled,
                "providerId": provider_id,
            }),
        );
    }
    ctx.events.publish(
        "profile-applied",
        json!({ "profileId": profile_id, "scope": scope.as_str() }),
    );
}

async fn save_settings(ctx: &WebCtx, args: Value) -> Result<Value, RpcError> {
    let incoming: AppSettings = arg(&args, "settings")?;
    let existing = get_settings();
    let merged = merge_settings_for_save(incoming, &existing);

    let unify_codex_changed =
        merged.unify_codex_session_history != existing.unify_codex_session_history;
    let unify_codex_enabled = merged.unify_codex_session_history;
    let stack_settings_changed = merged.codex_stack_classic_tools
        != existing.codex_stack_classic_tools
        || merged.codex_stack_subagent_model != existing.codex_stack_subagent_model
        || merged.codex_stack_subagent_reasoning_effort
            != existing.codex_stack_subagent_reasoning_effort
        || merged.codex_stack_auto_review_model != existing.codex_stack_auto_review_model;

    update_settings(merged).map_err(|e| RpcError::Internal(e.to_string()))?;

    if stack_settings_changed {
        if let Err(err) = crate::mode::controller::resync_codex_stack_catalog(&ctx.state).await {
            log::warn!("Codex 聚合设置变更后重写客户端配置失败，回滚设置: {err}");
            let mut rollback = get_settings();
            rollback.codex_stack_classic_tools = existing.codex_stack_classic_tools;
            rollback.codex_stack_subagent_model = existing.codex_stack_subagent_model.clone();
            rollback.codex_stack_subagent_reasoning_effort =
                existing.codex_stack_subagent_reasoning_effort.clone();
            rollback.codex_stack_auto_review_model =
                existing.codex_stack_auto_review_model.clone();
            if let Err(rollback_err) = update_settings(rollback) {
                log::error!("回滚 Codex 聚合设置失败: {rollback_err}");
            }
            return Err(RpcError::Internal(format!(
                "聚合设置未生效（Codex 配置重写失败）: {err}"
            )));
        }
    }

    if unify_codex_changed {
        if let Err(err) =
            crate::services::provider::reapply_current_codex_official_live(&ctx.state)
        {
            log::warn!("统一 Codex 会话历史开关变更后重写 live 配置失败，回滚设置: {err}");
            if let Err(rollback_err) = update_settings(existing.clone()) {
                log::error!("回滚统一会话开关设置失败: {rollback_err}");
            }
            return Err(RpcError::Internal(format!(
                "统一 Codex 会话历史开关未生效（live 配置重写失败）: {err}"
            )));
        }

        if unify_codex_enabled {
            tokio::task::spawn_blocking(|| {
                match crate::codex_history_migration::maybe_migrate_codex_official_history_to_unified_bucket() {
                    Ok(outcome) => {
                        if outcome.skipped_reason.is_none() {
                            log::info!(
                                "✓ Codex official history unify migration completed: jsonl_files={}, state_rows={}",
                                outcome.migrated_jsonl_files,
                                outcome.migrated_state_rows
                            );
                        }
                    }
                    Err(e) => log::warn!("✗ Codex official history unify migration failed: {e}"),
                }
            });
        } else {
            if let Err(err) = crate::settings::clear_codex_official_history_unify_migration() {
                log::warn!("清除统一会话迁移标记失败: {err}");
            }
            if let Err(err) = crate::settings::clear_codex_unify_migrate_existing() {
                log::warn!("清除统一会话迁移意愿失败: {err}");
            }
        }
    }

    ctx.events.publish("settings-updated", json!({}));
    Ok(json!(true))
}

/// 与桌面版 save_settings 相同的密钥保留语义：
/// 前端拿到的密码为空表示“保持现有”，不能把已保存的凭据冲掉。
fn merge_settings_for_save(
    mut incoming: AppSettings,
    existing: &AppSettings,
) -> AppSettings {
    match (&mut incoming.webdav_sync, &existing.webdav_sync) {
        (None, _) => incoming.webdav_sync = existing.webdav_sync.clone(),
        (Some(incoming_sync), Some(existing_sync))
            if incoming_sync.password.is_empty() && !existing_sync.password.is_empty() =>
        {
            incoming_sync.password = existing_sync.password.clone();
        }
        _ => {}
    }
    match (&mut incoming.s3_sync, &existing.s3_sync) {
        (None, _) => incoming.s3_sync = existing.s3_sync.clone(),
        (Some(incoming_sync), Some(existing_sync))
            if incoming_sync.secret_access_key.is_empty()
                && !existing_sync.secret_access_key.is_empty() =>
        {
            incoming_sync.secret_access_key = existing_sync.secret_access_key.clone();
        }
        _ => {}
    }
    incoming.local_migrations = existing.local_migrations.clone();
    incoming.proxy_client_host = existing.proxy_client_host.clone();
    incoming
}
