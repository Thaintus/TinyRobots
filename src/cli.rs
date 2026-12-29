use std::path::PathBuf;
use std::sync::Arc;

use chrono::Utc;
use clap::{Parser, Subcommand, ValueEnum};
use tokio::sync::watch;
use tracing::info;
use tracing_subscriber::EnvFilter;

use crate::config::load_config;
use crate::eval::{print_eval_report, run_live_eval, run_offline_checks, EvalSuite};
use crate::formatter::{format_event_message, format_latest_digest, format_local_time};
use crate::models::{Product, PushTarget, TargetType};
use crate::qq::webhook_bot::create_standalone_webhook_app;
use crate::qq::websocket_bot::QQWebSocketRunner;
use crate::service::MonitorService;
use crate::web::serve_web;

#[derive(Debug, Parser)]
#[command(
    name = "tinyrobots",
    version,
    about = "TinyRobots (Rust) — QQ Official Bot, Codex/Antigravity reset monitor, long-term memory chat & weather service"
)]
pub struct Cli {
    /// Path to YAML configuration file
    #[arg(
        short = 'c',
        long = "config",
        default_value = "config.yaml",
        global = true
    )]
    pub config: PathBuf,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ModeArg {
    Websocket,
    Webhook,
    #[value(name = "push_only")]
    PushOnly,
}

impl ModeArg {
    pub fn as_str(&self) -> &'static str {
        match self {
            ModeArg::Websocket => "websocket",
            ModeArg::Webhook => "webhook",
            ModeArg::PushOnly => "push_only",
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ProductArg {
    All,
    Codex,
    Antigravity,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum TargetTypeArg {
    C2c,
    Group,
    Channel,
}

impl From<TargetTypeArg> for TargetType {
    fn from(v: TargetTypeArg) -> Self {
        match v {
            TargetTypeArg::C2c => TargetType::C2c,
            TargetTypeArg::Group => TargetType::Group,
            TargetTypeArg::Channel => TargetType::Channel,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum EvalSuiteArg {
    All,
    Qa,
    Memory,
    Human,
    New,
    Adv,
}

impl From<EvalSuiteArg> for EvalSuite {
    fn from(v: EvalSuiteArg) -> Self {
        match v {
            EvalSuiteArg::All => EvalSuite::All,
            EvalSuiteArg::Qa => EvalSuite::Qa,
            EvalSuiteArg::Memory => EvalSuite::Memory,
            EvalSuiteArg::Human => EvalSuite::Human,
            EvalSuiteArg::New => EvalSuite::New,
            EvalSuiteArg::Adv => EvalSuite::Adv,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Run background monitoring loop, QQ bot gateway, and Web Admin Console
    Run {
        #[arg(long)]
        dry_run: bool,
        #[arg(long, value_enum)]
        mode: Option<ModeArg>,
        #[arg(long)]
        no_web: bool,
    },
    /// Run one poll cycle (or read-only live preview) across enabled sources
    Check {
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        preview: bool,
        #[arg(long = "source")]
        sources: Vec<String>,
    },
    /// Seed baseline events into SQLite without pushing notifications
    Seed {
        #[arg(long = "source")]
        sources: Vec<String>,
    },
    /// Display recent Codex / Antigravity reset events from SQLite
    Latest {
        #[arg(long, value_enum, default_value = "all")]
        product: ProductArg,
        #[arg(long, default_value_t = 8)]
        limit: usize,
        #[arg(long)]
        urls: bool,
    },
    /// Display configuration, DB summary, targets, and monitoring source health
    Status,
    /// Send a test QQ notification to configured/subscribed targets
    TestPush {
        #[arg(long, value_enum)]
        target_type: Option<TargetTypeArg>,
        #[arg(long)]
        target_id: Option<String>,
        #[arg(short = 'm', long)]
        message: Option<String>,
        /// Push the most recent recorded reset event using the live event formatter
        #[arg(long)]
        latest: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Run isolated model evaluation suite (Q&A, Memory, Human-likeness, New features)
    Eval {
        #[arg(long, value_enum, default_value = "all")]
        suite: EvalSuiteArg,
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// Run deterministic zero-network offline engine checks only
        #[arg(long)]
        offline: bool,
        /// Emit report as formatted JSON
        #[arg(long)]
        json: bool,
    },
}

fn init_tracing(default_level: &str) {
    let level = match default_level.trim().to_ascii_lowercase().as_str() {
        "trace" => "trace",
        "debug" => "debug",
        "warn" | "warning" => "warn",
        "error" => "error",
        _ => "info",
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .with_target(true)
        .try_init();
}

pub async fn run_cli(cli: Cli) -> i32 {
    if let Commands::Eval {
        offline: true,
        json,
        ..
    } = &cli.command
    {
        init_tracing("info");
        let rep = run_offline_checks();
        if *json {
            println!(
                "{}",
                serde_json::to_string_pretty(&rep).unwrap_or_else(|_| "{}".into())
            );
        } else {
            print_eval_report(&rep);
        }
        return if rep.passed == rep.total { 0 } else { 1 };
    }

    let cfg = match load_config(&cli.config) {
        Ok(c) => {
            init_tracing(&c.app.log_level);
            c
        }
        Err(err) => {
            init_tracing("info");
            eprintln!("配置加载失败：{err}");
            return 2;
        }
    };

    let service = match MonitorService::new(cfg) {
        Ok(s) => Arc::new(s),
        Err(err) => {
            eprintln!("服务初始化失败：{err}");
            return 2;
        }
    };

    let exit_code = match cli.command {
        Commands::Latest {
            product,
            limit,
            urls,
        } => {
            let filter = match product {
                ProductArg::All => None,
                ProductArg::Codex => Some(Product::Codex),
                ProductArg::Antigravity => Some(Product::Antigravity),
            };
            match service.store.get_latest_events(filter, limit, false) {
                Ok(events) => {
                    let url_mode = if urls {
                        "raw"
                    } else {
                        service.config.qq.url_mode.as_str()
                    };
                    println!(
                        "{}",
                        format_latest_digest(&events, &service.config.app.timezone, url_mode)
                    );
                    0
                }
                Err(err) => {
                    eprintln!("读取记录失败：{err}");
                    1
                }
            }
        }
        Commands::Status => {
            let targets = service.get_push_targets();
            let pending = service.store.count_pending_pushes().unwrap_or(0);
            let counts = service.store.count_events_by_status().unwrap_or_default();
            let overrides = service.store.get_source_overrides().unwrap_or_default();
            let states = service.store.list_source_states().unwrap_or_default();

            println!("Config      : {}", service.config.config_path.display());
            println!(
                "Database    : {} (FTS5={})",
                service.config.app.db_path.display(),
                service.store.fts_enabled()
            );
            println!(
                "QQ Bot      : mode={} credentials={} dry_run={}",
                service.config.qq.mode,
                service.config.qq.has_credentials(),
                service.config.qq.effective_dry_run()
            );
            println!(
                "Push Targets: {} | Pending Queue: {}",
                targets.len(),
                pending
            );
            println!("Events      : {:?}", counts);
            println!("Sources     : {}", service.config.sources.len());
            for src in &service.config.sources {
                let effective_on = overrides.get(&src.name).copied().unwrap_or(src.enabled);
                let flag = if effective_on { "ON " } else { "OFF" };
                let health = match states.get(&src.name) {
                    None => "尚未检查".to_string(),
                    Some(st) if st.last_checked_at.is_none() => "尚未检查".to_string(),
                    Some(st) if st.consecutive_errors > 0 => format!(
                        "异常(连续{}次) {}",
                        st.consecutive_errors,
                        st.last_error.as_deref().unwrap_or("")
                    ),
                    Some(st) => {
                        let ts = st
                            .last_success_at
                            .map(|d| format_local_time(d, &service.config.app.timezone))
                            .unwrap_or_else(|| "-".to_string());
                        format!(
                            "正常({ts}, seen={}, {}ms)",
                            st.total_seen, st.last_duration_ms
                        )
                    }
                };
                println!(
                    "  [{flag}] {:<26} ({:<18}) {}",
                    src.name, src.source_type, health
                );
            }
            0
        }
        Commands::Check {
            dry_run,
            preview,
            sources,
        } => {
            let filter = if sources.is_empty() {
                None
            } else {
                Some(sources.as_slice())
            };
            if preview {
                let results = service.preview_live(filter).await;
                for (src, res) in results {
                    if let Some(err) = res.error {
                        println!("[FAIL] {} ({}ms): {err}", src.name, res.duration_ms);
                    } else {
                        println!(
                            "[OK]   {} ({}ms): raw={}, matched={}",
                            src.name,
                            res.duration_ms,
                            res.raw_count,
                            res.events.len()
                        );
                        let mut evs = res.events;
                        evs.sort_by_key(|a| std::cmp::Reverse(a.published_at));
                        for ev in evs.into_iter().take(2) {
                            println!(
                                "  - [{}|{}] {}",
                                ev.product.label(),
                                ev.confidence.as_str(),
                                ev.title
                            );
                        }
                    }
                }
            } else {
                let s = service.poll_once(true, false, dry_run, filter).await;
                println!(
                    "Checked={} 304={} Failed={} Seeded={} New={} Suppressed={} Queued={} Sent={} DryRun={}",
                    s.sources_checked,
                    s.sources_not_modified,
                    s.sources_failed,
                    s.seeded,
                    s.new_events,
                    s.suppressed,
                    s.queued,
                    s.sent,
                    s.dry_run_sent
                );
                for ev in &s.matched_events {
                    println!(
                        "---\n{}",
                        format_event_message(
                            ev,
                            &service.config.app.timezone,
                            &service.config.qq.url_mode
                        )
                    );
                }
            }
            0
        }
        Commands::Seed { sources } => {
            let filter = if sources.is_empty() {
                None
            } else {
                Some(sources.as_slice())
            };
            let s = service.poll_once(true, true, true, filter).await;
            println!(
                "Seed complete: checked={}, failed={}, seeded={}",
                s.sources_checked, s.sources_failed, s.seeded
            );
            0
        }
        Commands::TestPush {
            target_type,
            target_id,
            message,
            latest,
            dry_run,
        } => {
            let targets: Vec<PushTarget> = match (target_type, target_id) {
                (Some(tt), Some(tid)) if !tid.trim().is_empty() => {
                    vec![PushTarget::new(tt.into(), tid.trim(), "cli")]
                }
                _ => service.get_push_targets(),
            };
            if targets.is_empty() {
                eprintln!(
                    "未找到任何推送目标（请在 .env 配置 OpenID 或先通过 QQ 发送 /subscribe）。"
                );
                return 1;
            }
            if latest && message.is_none() {
                let events = service.store.get_latest_events(None, 1, false).unwrap_or_default();
                let Some(ev) = events.first() else {
                    eprintln!("暂无已记录的重置事件可推送。");
                    return 1;
                };
                let mut failed = 0usize;
                for tgt in targets {
                    match service
                        .qq_client
                        .send_event(&tgt, ev, if dry_run { Some(true) } else { None })
                        .await
                    {
                        Ok(_) => println!("[OK]   {}", tgt.session_key()),
                        Err(err) => {
                            failed += 1;
                            eprintln!("[FAIL] {}: {err}", tgt.session_key());
                        }
                    }
                }
                return if failed == 0 { 0 } else { 1 };
            }
            let now_str = format_local_time(Utc::now(), &service.config.app.timezone);
            let body = message.unwrap_or_else(|| {
                format!("【测试通知】Codex / Antigravity 重置监控服务连接正常。\n时间：{now_str}")
            });
            let mut failed = 0usize;
            for tgt in targets {
                match service
                    .qq_client
                    .send_text(
                        &tgt,
                        &body,
                        None,
                        None,
                        if dry_run { Some(true) } else { None },
                    )
                    .await
                {
                    Ok(_) => println!("[OK]   {}", tgt.session_key()),
                    Err(err) => {
                        failed += 1;
                        eprintln!("[FAIL] {}: {err}", tgt.session_key());
                    }
                }
            }
            if failed == 0 {
                0
            } else {
                1
            }
        }
        Commands::Eval {
            suite,
            provider,
            model,
            offline,
            json,
        } => {
            let report_res = if offline {
                Ok(run_offline_checks())
            } else {
                run_live_eval(
                    &service,
                    suite.into(),
                    provider.as_deref(),
                    model.as_deref(),
                )
                .await
            };
            match report_res {
                Ok(rep) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&rep).unwrap_or_else(|_| "{}".into())
                        );
                    } else {
                        print_eval_report(&rep);
                    }
                    if offline && rep.passed < rep.total {
                        1
                    } else {
                        0
                    }
                }
                Err(err) => {
                    eprintln!("评测失败：{err}");
                    1
                }
            }
        }
        Commands::Run {
            dry_run,
            mode,
            no_web,
        } => {
            let effective_mode = mode
                .map(|m| m.as_str().to_string())
                .unwrap_or_else(|| service.config.qq.mode.clone());
            let (stop_tx, stop_rx) = watch::channel(false);

            let svc_poll = service.clone();
            let rx_poll = stop_rx.clone();
            let poll_task = tokio::spawn(async move {
                svc_poll.run_poll_loop(rx_poll, dry_run).await;
            });

            let ws_task = if effective_mode == "websocket" && service.config.qq.enabled && !dry_run
            {
                let runner = QQWebSocketRunner::new(service.clone(), false);
                let rx_ws = stop_rx.clone();
                Some(tokio::spawn(async move {
                    runner.run(rx_ws).await;
                }))
            } else {
                None
            };

            let web_enabled = service.config.web.enabled && !no_web;
            let want_webhook = effective_mode == "webhook" && service.config.qq.enabled;
            let combine_webhook = web_enabled
                && want_webhook
                && service.config.web.port == service.config.qq.webhook.port;

            let web_task = if web_enabled {
                let svc_w = service.clone();
                let rx_w = stop_rx.clone();
                Some(tokio::spawn(async move {
                    serve_web(svc_w, combine_webhook, rx_w).await;
                }))
            } else {
                None
            };

            let wh_task = if want_webhook && !combine_webhook {
                let addr = format!(
                    "{}:{}",
                    service.config.qq.webhook.host, service.config.qq.webhook.port
                );
                let app = create_standalone_webhook_app(service.clone());
                let mut rx_wh = stop_rx.clone();
                Some(tokio::spawn(async move {
                    match tokio::net::TcpListener::bind(&addr).await {
                        Ok(listener) => {
                            info!("QQ Webhook server listening on http://{addr}");
                            let _ = axum::serve(listener, app)
                                .with_graceful_shutdown(async move {
                                    let _ = rx_wh.changed().await;
                                })
                                .await;
                        }
                        Err(e) => eprintln!("Webhook bind failed ({addr}): {e}"),
                    }
                }))
            } else {
                None
            };

            let _ = tokio::signal::ctrl_c().await;
            info!("Shutting down TinyRobots...");
            let _ = stop_tx.send(true);
            let _ = poll_task.await;
            if let Some(t) = ws_task {
                let _ = t.await;
            }
            if let Some(t) = web_task {
                let _ = t.await;
            }
            if let Some(t) = wh_task {
                let _ = t.await;
            }
            0
        }
    };

    service.close();
    exit_code
}
