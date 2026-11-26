mod cli;
mod composition;
mod ui;

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use openipc_core::discovery::DiscoveryOptions;
use openipc_core::entities::CameraCredentials;
use openipc_core::majestic::{NightMode, PrometheusTextParser};
use openipc_core::traits::MajesticClient;
use openipc_devices::{CameraProbeService, DiscoveryAggregator, MajesticHttpClient};
use openipc_infra::{AppPaths, ThemeMode, UserSettings};
use openipc_web::{run_web_server, WebServerOptions};
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;

use crate::cli::{Cli, Commands, MajesticAction};
use crate::composition::build_app_context;
use crate::ui::RustIpcApp;

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,rust_ipc=info,openipc_web=info".into()),
        )
        .init();

    let cli = Cli::parse();
    let paths = match &cli.data_dir {
        Some(dir) => AppPaths::from_root(dir),
        None => AppPaths::default_app_paths(),
    };
    let settings = UserSettings::load(&paths.settings_path);
    let rt = Arc::new(Runtime::new()?);

    if let Some(cmd) = cli.command {
        return rt.block_on(run_cli_subcommand(cmd));
    }

    if cli.server_only {
        let admin_pw = std::env::var("OPENIPC_WEB_ADMIN_PASSWORD").ok();
        let ctx = build_app_context(paths, settings, admin_pw)?;
        if let Some(gen_pw) = &ctx.generated_admin_password {
            tracing::warn!("Generated initial web admin password for 'admin': {gen_pw}");
        }
        let opts = WebServerOptions {
            port: cli.port,
            bind_lan: cli.lan,
        };
        let shutdown = CancellationToken::new();
        let shutdown_sig = shutdown.clone();
        rt.spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            shutdown_sig.cancel();
        });
        rt.block_on(run_web_server(ctx.state, opts, shutdown))?;
        return Ok(());
    }

    let admin_pw = std::env::var("OPENIPC_WEB_ADMIN_PASSWORD").ok();
    let ctx_data = build_app_context(paths, settings, admin_pw)?;
    let theme = ctx_data.settings.theme;

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1360.0, 840.0])
            .with_min_inner_size([920.0, 600.0])
            .with_title("Rust-IPC — OpenIPC Viewer"),
        ..Default::default()
    };

    let rt_ui = rt.clone();
    eframe::run_native(
        "Rust-IPC",
        native_options,
        Box::new(move |cc| {
            if theme == ThemeMode::Light {
                cc.egui_ctx.set_visuals(egui::Visuals::light());
            } else {
                cc.egui_ctx.set_visuals(egui::Visuals::dark());
            }
            Ok(Box::new(RustIpcApp::new(rt_ui, ctx_data)))
        }),
    )
    .map_err(|e| anyhow::anyhow!("eframe error: {e}"))
}

async fn run_cli_subcommand(cmd: Commands) -> Result<()> {
    match cmd {
        Commands::Discover {
            sweep,
            range,
            timeout,
        } => {
            let agg = DiscoveryAggregator::new();
            let opts = DiscoveryOptions {
                timeout: Duration::from_secs(timeout),
                enable_onvif_ws_discovery: true,
                enable_mdns: true,
                enable_subnet_sweep: sweep,
                custom_ranges: range,
            };
            let found = agg.scan(&opts).await;
            println!("{}", serde_json::to_string_pretty(&found)?);
        }
        Commands::Probe {
            target,
            http_port,
            onvif_port,
            username,
            password,
        } => {
            let svc = CameraProbeService::new();
            let creds = username.map(|u| CameraCredentials::new(u, password.unwrap_or_default()));
            let res = svc.probe(&target, http_port, onvif_port, creds).await?;
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
        Commands::Majestic {
            host,
            port,
            username,
            password,
            action,
        } => {
            let client = MajesticHttpClient::new();
            let creds = username.map(|u| CameraCredentials::new(u, password.unwrap_or_default()));
            let ep = MajesticHttpClient::build_endpoint(&host, port, creds)?;
            match action {
                MajesticAction::Get => {
                    let info = client.get_info(&ep).await.unwrap_or_default();
                    let cfg = client.get_config(&ep).await?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "info": info,
                            "config": serde_json::from_str::<serde_json::Value>(&cfg.raw_json)?,
                        }))?
                    );
                }
                MajesticAction::Night { mode } => {
                    let parsed = NightMode::from_str_loose(&mode);
                    client.set_night_mode(&ep, parsed).await?;
                    println!("Night mode updated to {:?}", parsed);
                }
                MajesticAction::Metrics => {
                    let raw = client.get_metrics(&ep).await?;
                    let samples = PrometheusTextParser::parse(&raw);
                    println!("{}", serde_json::to_string_pretty(&samples)?);
                }
            }
        }
    }
    Ok(())
}
