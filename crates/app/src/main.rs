#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

//! Anvil application entry point.

use std::borrow::Cow;
use std::sync::Arc;

#[cfg(feature = "copilot")]
use anvil_ai::OpenAiAssistant;
use anvil_core::{
    AiAssistant, InMemoryProfileStore, JsonProfileStore, KeyringSecretStore, ProfileService,
    ProfileStore, ProviderRegistry, SecretStore,
};
use anvil_ui::icons::AnvilIcons;
use anvil_ui::runtime::TokioRuntime;
use anvil_ui::session::{LoadOutcome, SessionStore, SharedSessionStore, resolve_window_bounds};
use anvil_ui::state::AppServices;
use anvil_ui::workspace_view::WorkspaceView;
use gpui_kit::component::TitleBar;
use gpui_kit::{
    AppContext as _, Bounds, TaskExt as _, WindowBounds, WindowOptions, point, px, size,
};
use tracing_subscriber::EnvFilter;

mod demo;
mod icon_assets;
#[cfg(windows)]
mod win_icon;

#[cfg(not(feature = "copilot"))]
struct NoopAiAssistant;

#[cfg(not(feature = "copilot"))]
#[async_trait::async_trait]
impl anvil_core::AiAssistant for NoopAiAssistant {
    fn is_configured(&self) -> bool {
        false
    }
    fn config(&self) -> anvil_core::AiConfig {
        anvil_core::AiConfig::default()
    }
    async fn update_config(
        &self,
        _config: anvil_core::AiConfig,
        _new_api_key: Option<String>,
    ) -> anvil_core::CoreResult<()> {
        Ok(())
    }
    async fn assist_sql(
        &self,
        _request: anvil_core::SqlAssistRequest,
        _cancel: anvil_core::CancellationToken,
    ) -> anvil_core::CoreResult<anvil_core::SqlAssistResponse> {
        Err(anvil_core::CoreError::Unsupported(
            "Copilot feature disabled",
        ))
    }
    async fn analyze_logs(
        &self,
        _request: anvil_core::LogAnalysisRequest,
        _cancel: anvil_core::CancellationToken,
    ) -> anvil_core::CoreResult<anvil_core::LogAnalysisResponse> {
        Err(anvil_core::CoreError::Unsupported(
            "Copilot feature disabled",
        ))
    }
}

fn init_tracing() {
    let filter = EnvFilter::from_default_env()
        .add_directive(
            "tokio_postgres=info"
                .parse()
                .expect("valid tracing directive"),
        )
        .add_directive(
            "tokio_postgres::simple_query=info"
                .parse()
                .expect("valid tracing directive"),
        );
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

/// Asset source that serves Anvil's extra icons on top of the component bundle.
struct CompositeAssets;

impl gpui_kit::AssetSource for CompositeAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = icon_assets::load(path) {
            return Ok(Some(bytes));
        }
        if let Some(bytes) = AnvilIcons.load(path)? {
            return Ok(Some(bytes));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<gpui_kit::SharedString>> {
        let mut paths = gpui_kit::assets::Assets.list(path)?;
        paths.extend(AnvilIcons.list(path)?);
        paths.extend(
            icon_assets::PATHS
                .iter()
                .copied()
                .filter(|name| name.starts_with(path))
                .map(Into::into),
        );
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

fn main() {
    init_tracing();

    let demo = std::env::args().skip(1).any(|arg| arg == "--demo")
        || std::env::var("ANVIL_DEMO").ok().as_deref() == Some("1");

    let runtime = match TokioRuntime::new() {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!(error = %err, "could not start the I/O runtime");
            eprintln!("Anvil could not start its I/O runtime: {err}");
            return;
        }
    };

    let (store, startup_warning): (Arc<dyn ProfileStore>, Option<String>) = if demo {
        let store = InMemoryProfileStore::new();
        for profile in demo::profiles() {
            if let Err(err) = store.upsert(profile) {
                tracing::warn!(error = %err, "could not seed a demo connection");
            }
        }
        (Arc::new(store), None)
    } else {
        match JsonProfileStore::open_default() {
            Ok(store) => (Arc::new(store), None),
            Err(err) => {
                let warning = format!(
                    "The profile store could not be opened ({err}). Connections are kept in \
                     memory and will not survive a restart."
                );
                tracing::warn!(error = %err, "falling back to an in-memory profile store");
                (Arc::new(InMemoryProfileStore::default()), Some(warning))
            }
        }
    };

    let secrets: Arc<dyn SecretStore> = Arc::new(KeyringSecretStore::default());
    let profiles = Arc::new(ProfileService::new(store, secrets.clone()));
    let providers = ProviderRegistry::new();
    #[cfg(feature = "provider-postgres")]
    providers.register(Arc::new(anvil_provider_postgres::PostgresProviderFactory));
    #[cfg(feature = "provider-mssql")]
    providers.register(Arc::new(anvil_provider_mssql::MssqlProviderFactory));
    #[cfg(feature = "provider-redis")]
    providers.register(Arc::new(anvil_provider_redis::RedisProviderFactory));
    #[cfg(feature = "provider-rabbitmq")]
    providers.register(Arc::new(anvil_provider_rabbitmq::RabbitMqProviderFactory));
    #[cfg(feature = "provider-s3")]
    providers.register(Arc::new(anvil_provider_s3::MinioProviderFactory));
    #[cfg(feature = "provider-mongodb")]
    providers.register(Arc::new(anvil_provider_mongodb::MongoDbFactory));
    #[cfg(feature = "provider-sqlite")]
    providers.register(Arc::new(anvil_provider_sqlite::SqliteProviderFactory));
    #[cfg(feature = "provider-csv")]
    providers.register(Arc::new(anvil_provider_csv::CsvProviderFactory));
    #[cfg(feature = "provider-nats")]
    providers.register(Arc::new(anvil_provider_nats::NatsProviderFactory));
    #[cfg(feature = "provider-mqtt")]
    providers.register(Arc::new(anvil_provider_mqtt::MqttProviderFactory));
    #[cfg(feature = "provider-firebird")]
    providers.register(Arc::new(anvil_provider_firebird::FirebirdProviderFactory));

    if demo {
        // Registered last so the in-process factories replace the real ones for the demo run.
        #[cfg(feature = "provider-postgres")]
        providers.register(Arc::new(demo::DemoPostgresFactory::default()));
        #[cfg(feature = "provider-redis")]
        providers.register(Arc::new(demo::DemoRedisFactory));
        #[cfg(feature = "provider-rabbitmq")]
        providers.register(Arc::new(demo::DemoRabbitMqFactory));
        #[cfg(feature = "provider-s3")]
        providers.register(Arc::new(demo::DemoMinioFactory));
        #[cfg(feature = "provider-mongodb")]
        providers.register(Arc::new(demo::DemoMongoDbFactory));
        #[cfg(feature = "provider-sqlite")]
        providers.register(Arc::new(demo::DemoSqliteFactory));
        #[cfg(feature = "provider-csv")]
        providers.register(Arc::new(demo::DemoCsvFactory));
        #[cfg(feature = "provider-nats")]
        providers.register(Arc::new(demo::DemoNatsFactory));
        #[cfg(feature = "provider-mqtt")]
        providers.register(Arc::new(demo::DemoMqttFactory));
    }
    let ai: Arc<dyn AiAssistant> = if demo {
        Arc::new(demo::DemoAiAssistant::new())
    } else {
        #[cfg(feature = "copilot")]
        {
            Arc::new(OpenAiAssistant::open_default(secrets.clone()))
        }
        #[cfg(not(feature = "copilot"))]
        {
            Arc::new(NoopAiAssistant)
        }
    };
    let services = AppServices {
        profiles,
        secrets,
        providers: Arc::new(providers),
        ai,
        startup_warning,
    };

    gpui_kit::application()
        .with_assets(CompositeAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            cx.set_global(runtime);
            cx.set_global(services);
            let min_window_size = size(px(900.), px(600.));
            let mut window_bounds = WindowBounds::Windowed(Bounds::new(
                point(px(80.), px(80.)),
                size(px(1180.), px(780.)),
            ));
            if !demo && let Some(path) = SessionStore::default_path() {
                let store = Arc::new(SessionStore::new(path));
                if let LoadOutcome::Loaded(session) = store.load()
                    && let Some(saved_window) = session.window
                {
                    let mut displays = Vec::new();
                    let primary_id = cx.primary_display().map(|display| {
                        let id = display.id();
                        displays.push(display.visible_bounds());
                        id
                    });
                    for display in cx.displays() {
                        if primary_id != Some(display.id()) {
                            displays.push(display.visible_bounds());
                        }
                    }
                    window_bounds = resolve_window_bounds(saved_window, &displays, min_window_size);
                }
                cx.set_global(SharedSessionStore(store));
            }
            anvil_ui::init(cx);

            let mut options = WindowOptions {
                window_bounds: Some(window_bounds),
                window_min_size: Some(min_window_size),
                ..TitleBar::window_options()
            };
            if let Some(titlebar) = options.titlebar.as_mut() {
                titlebar.title = Some("Anvil".into());
            }

            let window = cx.open_window(options, move |window, cx| {
                window.set_window_title("Anvil");
                let workspace = cx.new(|cx| WorkspaceView::new(window, cx));
                if demo {
                    let demo_view = std::env::var("ANVIL_DEMO_VIEW")
                        .unwrap_or_default()
                        .trim()
                        .to_ascii_lowercase();
                    workspace.update(cx, |workspace, cx| match demo_view.as_str() {
                        "logs" => {
                            workspace.open_demo_connection("score", demo::DEMO_QUERY, window, cx);
                            workspace.open_demo_logs_with_focus(
                                "ci-dev",
                                "backend/api",
                                "pod-128".to_string(),
                                true,
                                window,
                                cx,
                            );
                        }
                        "sqlite" => {
                            workspace.open_demo_connection(
                                "sqlite-local",
                                "SELECT * FROM customers",
                                window,
                                cx,
                            );
                        }
                        "csv" => {
                            workspace.open_demo_connection(
                                "csv-reports",
                                "SELECT * FROM orders",
                                window,
                                cx,
                            );
                        }
                        "redis" => workspace.open_demo_panel("cache-prod", window, cx),
                        "rabbitmq" => workspace.open_demo_panel("mq-dev", window, cx),
                        "nats" => workspace.open_demo_panel("nats-dev", window, cx),
                        "mqtt" => workspace.open_demo_panel("mqtt-iot", window, cx),
                        "minio" => workspace.open_demo_panel("storage-dev", window, cx),
                        "mongodb" => workspace.open_demo_mongo_collection(
                            "catalog-dev",
                            "shop",
                            "orders",
                            window,
                            cx,
                        ),
                        _ => {
                            workspace.open_demo_connection("score", demo::DEMO_QUERY, window, cx);
                            workspace.open_demo_logs_with_focus(
                                "ci-dev",
                                "backend/api",
                                "pod-128".to_string(),
                                false,
                                window,
                                cx,
                            );
                        }
                    });
                }
                cx.new(|cx| gpui_kit::component::Root::new(workspace, window, cx))
            });

            // The native window exists now, so hand Windows the embedded mark for both the
            // caption and the taskbar. This stays a runtime call: a build script or an `.rc`
            // manifest would collide with GPUI's own embedded Windows manifest.
            #[cfg(windows)]
            win_icon::apply_to_current_thread_windows();

            // Registered after the workspace so the workspace's quit observer runs first and
            // every live connection is disconnected while the I/O runtime still exists.
            cx.on_app_quit(|cx| {
                if cx.has_global::<TokioRuntime>() {
                    cx.remove_global::<TokioRuntime>().shutdown();
                }
                async {}
            })
            .detach();

            window.detach_and_log_err(cx);
        });
}
