from __future__ import annotations

import argparse
import asyncio
import logging
import signal
import sys
from datetime import datetime, timezone
from pathlib import Path

from .config import Config, load_config
from .formatter import format_event_message, format_latest_digest, format_local_time
from .models import PushTarget, TargetType
from .qq.websocket_bot import QQWebSocketRunner
from .service import MonitorService


def _configure_logging(level_name: str) -> None:
    level = getattr(logging, level_name.upper(), logging.INFO)
    logging.basicConfig(
        level=level,
        format="%(asctime)s [%(levelname)s] %(name)s: %(message)s",
        datefmt="%Y-%m-%d %H:%M:%S",
    )
    logging.getLogger("httpx").setLevel(logging.WARNING)
    logging.getLogger("httpcore").setLevel(logging.WARNING)


def _install_stop_signals(stop_event: asyncio.Event) -> None:
    loop = asyncio.get_running_loop()
    for sig_name in ("SIGINT", "SIGTERM"):
        sig = getattr(signal, sig_name, None)
        if sig is None:
            continue
        try:
            loop.add_signal_handler(sig, stop_event.set)
        except (NotImplementedError, RuntimeError):
            # Windows ProactorEventLoop does not support add_signal_handler; KeyboardInterrupt is caught in main()
            pass


async def _cmd_run(cfg: Config, *, dry_run: bool, mode_override: str | None, no_web: bool = False) -> int:
    mode = (mode_override or cfg.qq.mode).lower()
    service = MonitorService(cfg)
    stop_event = asyncio.Event()
    _install_stop_signals(stop_event)
    log = logging.getLogger(__name__)

    try:
        tasks: list[asyncio.Task[object]] = [
            asyncio.create_task(service.run_poll_loop(stop_event, dry_run=dry_run), name="poll-loop")
        ]

        if mode == "websocket" and cfg.qq.enabled and not dry_run:
            ws_runner = QQWebSocketRunner(service)
            tasks.append(asyncio.create_task(ws_runner.run(stop_event), name="qq-websocket"))
        elif mode == "push_only":
            log.info("Running in push_only mode (no QQ interactive gateway).")

        want_web = cfg.web.enabled and not no_web
        want_webhook = mode == "webhook" and cfg.qq.enabled

        if want_web or want_webhook:
            import uvicorn

            if want_web:
                from .web.app import create_web_app

                if not cfg.web.has_password:
                    log.warning("Web console enabled without ADMIN_PASSWORD; admin APIs will stay locked (HTTP 503).")
                app = create_web_app(service, include_webhook=want_webhook)
                host = cfg.web.host
                port = cfg.web.port
                ssl_cert = cfg.web.ssl_certfile or None
                ssl_key = cfg.web.ssl_keyfile or None
                scheme = "https" if (ssl_cert and ssl_key) else "http"
                log.info(
                    "Starting Web Admin Console at %s://%s:%d (webhook_mounted=%s)",
                    scheme,
                    host,
                    port,
                    want_webhook,
                )
            else:
                from .qq.webhook_bot import create_webhook_app

                app = create_webhook_app(service)
                host = cfg.qq.webhook.host
                port = cfg.qq.webhook.port
                ssl_cert = None
                ssl_key = None

            uv_cfg = uvicorn.Config(
                app,
                host=host,
                port=port,
                log_level=cfg.app.log_level.lower(),
                ssl_certfile=ssl_cert,
                ssl_keyfile=ssl_key,
            )
            server = uvicorn.Server(uv_cfg)

            async def _serve_http() -> None:
                await server.serve()
                stop_event.set()

            async def _watch_stop() -> None:
                await stop_event.wait()
                server.should_exit = True

            tasks.append(asyncio.create_task(_serve_http(), name="http-server"))
            tasks.append(asyncio.create_task(_watch_stop(), name="http-server-stop"))

        await asyncio.gather(*tasks)
    except asyncio.CancelledError:
        stop_event.set()
    finally:
        await service.close()
    return 0


async def _cmd_check(cfg: Config, *, dry_run: bool, preview: bool, source_filter: list[str] | None) -> int:
    service = MonitorService(cfg)
    names = set(source_filter) if source_filter else None
    try:
        if preview:
            pairs = await service.preview_live(source_names=names)
            print(f"=== 实时只读预览（不写入 SQLite，共 {len(pairs)} 个源）===")
            for src, res in pairs:
                if res.error:
                    print(f"[FAIL] {src.name} ({src.label}): {res.error} ({res.duration_ms}ms)")
                    continue
                print(
                    f"[ OK ] {src.name} ({src.label}): 原始 {res.raw_count} 条，"
                    f"命中 {len(res.events)} 条 ({res.duration_ms}ms)"
                )
                recent = sorted(res.events, key=lambda e: e.published_at, reverse=True)[:2]
                for ev in recent:
                    t_str = format_local_time(ev.published_at, cfg.app.timezone)
                    print(f"       - [{ev.product}|{ev.confidence}|{ev.event_kind}] {t_str} | {ev.title[:80]}")
            return 0

        summary = await service.poll_once(force_all=True, dry_run=dry_run, source_names=names)
        print(
            f"检查完成：源={summary.sources_checked}（304跳过={summary.sources_not_modified}，失败={summary.sources_failed}）| "
            f"基线录入={summary.seeded} | 新匹配={summary.new_events} | 去重抑制={summary.suppressed} | "
            f"入队={summary.queued} | 发送={summary.sent} | DryRun={summary.dry_run_sent} | 失败={summary.failed_pushes}"
        )
        for ev in summary.matched_events:
            print("-" * 50)
            print(format_event_message(ev, tz_name=cfg.app.timezone, url_mode=cfg.qq.url_mode))
        return 0
    finally:
        await service.close()


async def _cmd_seed(cfg: Config, *, source_filter: list[str] | None) -> int:
    service = MonitorService(cfg)
    names = set(source_filter) if source_filter else None
    try:
        summary = await service.poll_once(force_all=True, seed_only=True, source_names=names)
        print(
            f"基线初始化完成：检查 {summary.sources_checked} 个源（失败 {summary.sources_failed}），"
            f"录入历史记录 {summary.seeded} 条（未发送任何 QQ 通知）。"
        )
        return 0
    finally:
        await service.close()


async def _cmd_latest(cfg: Config, *, product: str, limit: int, show_urls: bool) -> int:
    service = MonitorService(cfg)
    try:
        events = service.store.get_latest_events(
            product=None if product == "all" else product,
            limit=limit,
        )
        mode = "raw" if show_urls else cfg.qq.url_mode
        print(format_latest_digest(events, tz_name=cfg.app.timezone, url_mode=mode))
        return 0
    finally:
        await service.close()


async def _cmd_status(cfg: Config) -> int:
    service = MonitorService(cfg)
    try:
        states = service.store.list_source_states()
        counts = service.store.count_events()
        targets = service.get_push_targets()
        pending = service.store.count_pending_pushes()
        print(f"配置文件: {cfg.config_path}")
        print(f"数据库:   {cfg.app.db_path}")
        print(f"QQ 模式:  {cfg.qq.mode} | 凭证已配置: {cfg.qq.has_credentials} | DryRun: {cfg.qq.effective_dry_run}")
        print(f"推送目标: {len(targets)} 个（待重试队列: {pending}）")
        for t in targets:
            print(f"  - {t.target_type}:{t.target_id} ({t.origin})")
        print(f"事件统计: {counts}")
        print("数据源状态:")
        overrides = service.store.get_source_overrides()
        for src in cfg.sources:
            is_on = service.is_source_enabled(src, overrides)
            flag = "ON " if is_on else "OFF"
            st = states.get(src.name)
            if not st or not st.last_checked_at:
                detail = "尚未检查"
            elif st.last_error:
                detail = f"ERROR x{st.consecutive_errors}: {st.last_error}"
            else:
                t_str = format_local_time(st.last_checked_at, cfg.app.timezone)
                detail = f"OK ({t_str}, seen={st.total_seen}, raw={st.last_raw_count}, {st.last_duration_ms}ms)"
            print(f"  [{flag}] {src.name:<24} [{src.tier:<9}] {src.interval_seconds:>3}s | {detail}")
        return 0
    finally:
        await service.close()


async def _cmd_test_push(
    cfg: Config,
    *,
    target_type: TargetType | None,
    target_id: str | None,
    message: str | None,
    dry_run: bool,
) -> int:
    service = MonitorService(cfg)
    try:
        if target_type and target_id:
            targets = [PushTarget(target_type, target_id)]
        else:
            targets = service.get_push_targets()

        if not targets:
            print("未找到任何推送目标。请先在 .env 配置 QQ_C2C_OPENIDS，或通过 --target-type / --target-id 指定。", file=sys.stderr)
            return 1

        now_str = format_local_time(datetime.now(timezone.utc), cfg.app.timezone)
        text = message or f"【测试通知】Codex / Antigravity 重置监控服务连接正常。\n时间：{now_str}"

        exit_code = 0
        for t in targets:
            try:
                resp = await service.qq_client.send_text(t, text, dry_run_override=(True if dry_run else None))
                print(f"[OK] -> {t.target_type}:{t.target_id} | resp={resp}")
            except Exception as exc:
                exit_code = 1
                print(f"[FAIL] -> {t.target_type}:{t.target_id} | {exc}", file=sys.stderr)
        return exit_code
    finally:
        await service.close()


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="tinyrobots",
        description="监控 Codex 与 Antigravity 全局额度重置公告，并通过 QQ 官方机器人推送。",
    )
    parser.add_argument(
        "-c",
        "--config",
        default="config.yaml",
        help="配置文件路径（默认: config.yaml）",
    )
    sub = parser.add_subparsers(dest="command", required=True)

    p_run = sub.add_parser("run", help="启动常驻监控服务（并按配置启动 QQ 网关与 Web 控制台）")
    p_run.add_argument("--dry-run", action="store_true", help="仅记录/打印通知，不实际调用 QQ 发送接口")
    p_run.add_argument("--mode", choices=["websocket", "webhook", "push_only"], help="临时覆盖 qq.mode")
    p_run.add_argument("--no-web", action="store_true", help="禁用内置 Web 配置控制台")

    p_check = sub.add_parser("check", help="立即执行一次全量抓取检查")
    p_check.add_argument("--dry-run", action="store_true", help="模拟推送，不实际发送 QQ 消息")
    p_check.add_argument("--preview", action="store_true", help="只读实时预览，不写入 SQLite")
    p_check.add_argument("--source", action="append", help="仅检查指定 source name（可多次传入）")

    p_seed = sub.add_parser("seed", help="抓取所有启用源并录入历史基线（不发送通知）")
    p_seed.add_argument("--source", action="append", help="仅初始化指定 source name")

    p_latest = sub.add_parser("latest", help="查看本地库中最近的重置记录")
    p_latest.add_argument("--product", choices=["all", "codex", "antigravity"], default="all")
    p_latest.add_argument("--limit", type=int, default=8)
    p_latest.add_argument("--urls", action="store_true", help="强制显示完整链接")

    sub.add_parser("status", help="查看配置、订阅目标与各数据源健康状态")

    p_test = sub.add_parser("test-push", help="向 QQ 发送一条测试推送")
    p_test.add_argument("--target-type", choices=["c2c", "group", "channel"])
    p_test.add_argument("--target-id")
    p_test.add_argument("--message", "-m", help="自定义测试文本")
    p_test.add_argument("--dry-run", action="store_true")

    return parser


def main(argv: list[str] | None = None) -> None:
    parser = _build_parser()
    args = parser.parse_args(argv)

    cfg_path = Path(args.config)
    try:
        cfg = load_config(cfg_path)
    except Exception as exc:
        print(f"加载配置失败 ({cfg_path}): {exc}", file=sys.stderr)
        sys.exit(2)

    _configure_logging(cfg.app.log_level)

    try:
        if args.command == "run":
            code = asyncio.run(_cmd_run(cfg, dry_run=args.dry_run, mode_override=args.mode, no_web=args.no_web))
        elif args.command == "check":
            code = asyncio.run(
                _cmd_check(cfg, dry_run=args.dry_run, preview=args.preview, source_filter=args.source)
            )
        elif args.command == "seed":
            code = asyncio.run(_cmd_seed(cfg, source_filter=args.source))
        elif args.command == "latest":
            code = asyncio.run(
                _cmd_latest(cfg, product=args.product, limit=args.limit, show_urls=args.urls)
            )
        elif args.command == "status":
            code = asyncio.run(_cmd_status(cfg))
        elif args.command == "test-push":
            code = asyncio.run(
                _cmd_test_push(
                    cfg,
                    target_type=args.target_type,
                    target_id=args.target_id,
                    message=args.message,
                    dry_run=args.dry_run,
                )
            )
        else:
            parser.print_help()
            code = 2
    except KeyboardInterrupt:
        print("\n收到中断信号，已停止。")
        code = 0

    sys.exit(code)


if __name__ == "__main__":
    main()
