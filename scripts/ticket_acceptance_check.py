#!/usr/bin/env python3
"""ticket 本轮改动验收自检（只读）。

对应 2026-11-07 部署的 6.1/6.3/6.4 + 批 8 补跑，验收日默认由 `--date` 指定。

    python3 scripts/ticket_acceptance_check.py --date 2026-11-09 --phase open
    python3 scripts/ticket_acceptance_check.py --date 2026-11-09 --phase close

退出码：0=没有 FAIL（含 PENDING）；1=有 FAIL。
PENDING 不当作错误，避免定时任务把「还没到时间」报成告警。
"""

from __future__ import annotations

import argparse
import json
import re
import sqlite3
import subprocess
import sys
from datetime import datetime, timedelta
from pathlib import Path
from zoneinfo import ZoneInfo

RUNTIME = Path.home() / ".local/share/stock-analysis-runtime"
DB = RUNTIME / "data" / "stock_analysis.db"


def db_ro() -> sqlite3.Connection:
    return sqlite3.connect(f"file:{DB}?mode=ro", uri=True)


def prev_trading_date(conn: sqlite3.Connection, date: str) -> str | None:
    row = conn.execute(
        "SELECT MAX(date) FROM stock_daily WHERE date < ?", (date,)
    ).fetchone()
    return row[0] if row and row[0] else None


def check(name: str, ok: bool | None, detail: str) -> str:
    status = "PASS" if ok is True else ("FAIL" if ok is False else "PENDING")
    print(f"{status:7} {name}: {detail}")
    return status


def bundle_counts(date: str) -> dict[str, int]:
    base = RUNTIME / "data" / "ticket_evidence" / date
    counts = {"01_p01": 0, "02_auction": 0, "03_trigger": 0, "other": 0}
    if not base.is_dir():
        return counts
    for path in base.glob("*.json"):
        stem = path.stem.rsplit("-", 1)[-1]
        if stem == "01":
            counts["01_p01"] += 1
        elif stem == "02":
            counts["02_auction"] += 1
        elif stem == "03":
            counts["03_trigger"] += 1
        else:
            counts["other"] += 1
    return counts


def classify_push(first_line: str) -> str:
    """按推送首行归类（push_log 的 .md 首行带日期，是唯一可靠的日期证据）。"""
    if "09:25" in first_line and "竞价" in first_line:
        return "auction_0925"
    if "趋势复核" in first_line:
        return "auction_trend"
    if "突破确认" in first_line or "候选触发" in first_line:
        return "candidate_triggered"
    if "持仓建议" in first_line or "持仓风险" in first_line:
        return "holding_plan"
    if "明日观察池" in first_line:
        return "tomorrow_watch"
    if "明日计划" in first_line:
        return "tomorrow_plan"
    if "竞价热点量能" in first_line:
        return "auction_volume"
    if "定向监控" in first_line:
        return "intraday_watch"
    return "other"


def push_bodies(date: str) -> dict[str, list[str]]:
    """按推送正文归类。注意：push_log 目录名是**推送日期**，不是业务日——
    明日计划/明日观察池这类收盘后才生成的消息可能落在次日目录，因此同时扫 T 和 T+1。
    """
    try:
        next_day = (datetime.strptime(date, "%Y-%m-%d") + timedelta(days=1)).strftime("%Y-%m-%d")
    except ValueError:
        next_day = date
    grouped: dict[str, list[str]] = {}
    for day in (date, next_day):
        base = RUNTIME / "data" / "push_log" / day
        if not base.is_dir():
            continue
        for path in sorted(base.glob("*.md")):
            try:
                text = path.read_text(encoding="utf-8", errors="replace")
            except OSError:
                continue
            lines = text.splitlines()
            if not lines:
                continue
            # 首行若写了日期，就必须是本次业务日：push_log 目录是推送日，
            # 明日计划等跨日消息会落在次日目录，不能按目录日期归属。
            first_line_dates = re.findall(r"\d{4}-\d{2}-\d{2}", lines[0])
            if first_line_dates and date not in first_line_dates:
                continue
            grouped.setdefault(classify_push(lines[0]), []).append(text)
    return grouped


def durable_bodies(date: str, marker: str) -> list[str]:
    """从 durable 投递审计 JSON 里取渲染正文（P-02 这类 counted 推送不写 .md）。"""
    base = RUNTIME / "data" / "push_log" / date
    if not base.is_dir():
        return []
    bodies: list[str] = []
    for path in sorted(base.glob("*.json")):
        try:
            payload = json.loads(path.read_text(encoding="utf8"))
        except (OSError, ValueError):
            continue
        text = payload.get("rendered_content") or ""
        if marker in text:
            bodies.append(text)
    return bodies


def delivery_presence(push_kind: str, date: str) -> int:
    """durable_delivery 里某类推送当日的决策条数（正文不落库，只能证明投递发生过）。"""
    path = RUNTIME / "data" / "durable_delivery.sqlite3"
    if not path.exists():
        return -1
    try:
        conn = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
        row = conn.execute(
            "SELECT COUNT(*) FROM delivery_decisions WHERE push_kind=? AND business_date=?",
            (push_kind, date),
        ).fetchone()
        conn.close()
        return int(row[0]) if row else 0
    except sqlite3.Error:
        return -1


def analytics_presence(template_id: str, date: str) -> int:
    """push_analytics 里某模板当日的渲染条数（含 rendered_len，可看正文长度是否变化）。"""
    path = RUNTIME / "data" / "push_analytics.db"
    if not path.exists():
        return -1
    try:
        conn = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
        row = conn.execute(
            "SELECT COUNT(*) FROM push_analytics WHERE template_id=? AND substr(ts,1,10)=?",
            (template_id, date),
        ).fetchone()
        conn.close()
        return int(row[0]) if row else 0
    except sqlite3.Error:
        return -1


def log_tail(limit_mb: int = 64) -> str:
    path = RUNTIME / "logs" / "monitor-launchd.stderr.log"
    if not path.exists():
        return ""
    size = path.stat().st_size
    with path.open("rb") as handle:
        handle.seek(max(0, size - limit_mb * 1024 * 1024))
        return handle.read().decode("utf-8", "replace")


def main() -> int:
    global RUNTIME, DB
    parser = argparse.ArgumentParser()
    parser.add_argument("--date", default=None)
    parser.add_argument("--phase", choices=["open", "close", "all"], default="all")
    parser.add_argument("--root", type=Path, default=RUNTIME)
    args = parser.parse_args()
    if args.date is None:
        args.date = datetime.now(ZoneInfo("Asia/Shanghai")).date().isoformat()
    RUNTIME = args.root
    DB = RUNTIME / "data" / "stock_analysis.db"
    if not DB.exists():
        print(f"FAIL    主库不存在: {DB}")
        return 1

    statuses: list[str] = []
    today = datetime.now(ZoneInfo("Asia/Shanghai")).date().isoformat()
    now = datetime.now(ZoneInfo("Asia/Shanghai"))
    future = args.date > today
    # 非交易日（周末，或过去某日没有日线）→ 所有按时间表检查一律 PENDING，
    # 避免把“周末没有竞价/没有日线”报成 FAIL。
    try:
        weekday = datetime.strptime(args.date, "%Y-%m-%d").weekday()
    except ValueError:
        weekday = 0
    if weekday >= 5:
        non_trading = True
    elif args.date < today:
        probe = sqlite3.connect(f"file:{DB}?mode=ro", uri=True)
        try:
            rows = probe.execute(
                "SELECT COUNT(*) FROM stock_daily WHERE date=?", (args.date,)
            ).fetchone()[0]
        finally:
            probe.close()
        non_trading = rows == 0
    else:
        non_trading = False

    def pending_before(hhmm: str) -> bool:
        if non_trading:
            return True
        return future or (args.date == today and now.strftime("%H%M") < hhmm)

    conn = db_ro()
    try:
        # 1) 进程与启动（每次运行都查）
        pid_file = RUNTIME / "logs" / "monitor-launchd.stderr.log"
        running = subprocess.run(
            ["pgrep", "-f", str(RUNTIME / "target/release/monitor")],
            capture_output=True,
            text=True,
        ).stdout.strip()
        statuses.append(check("monitor 进程", bool(running), f"pid={running or '无'}"))

        # 2) 证据包（按 occurrence 分类）
        counts = bundle_counts(args.date)
        total = sum(counts.values())
        evidence_ok: bool | None = (
            True if total > 0 else (None if (future or pending_before("1500")) else False)
        )
        statuses.append(
            check(
                "6.3 证据包",
                evidence_ok,
                f"P01={counts['01_p01']} 竞价={counts['02_auction']} 触发={counts['03_trigger']} 其他={counts['other']}",
            )
        )

        # 3) 09:25 竞价推送 marker
        marker = RUNTIME / "data" / "auction_price" / args.date
        detail = marker.read_text(encoding="utf-8").strip() if marker.exists() else "无 marker"
        statuses.append(
            check(
                "09:25 竞价推送",
                marker.exists() if not pending_before("0926") else None,
                detail[:160],
            )
        )

        # 4) 15:40 补跑（上一交易日 marker）
        prev = prev_trading_date(conn, args.date)
        if prev is None:
            statuses.append(check("淘汰补跑", None, "找不到上一交易日"))
        else:
            evict = RUNTIME / "data" / "ticket_eviction" / prev
            detail = evict.read_text(encoding="utf-8").strip() if evict.exists() else f"无 {prev} marker"
            statuses.append(
                check(
                    "淘汰补跑（上一交易日）",
                    evict.exists(),
                    detail,
                )
            )

        # 5) 当日淘汰事件数
        evicted = conn.execute(
            "SELECT COUNT(*) FROM ticket_event WHERE event_kind='evicted' AND date(event_at)=date(?)",
            (args.date,),
        ).fetchone()[0]
        statuses.append(
            check(
                "当日淘汰事件",
                evicted > 0 if not pending_before("2145") else None,
                f"evicted={evicted}",
            )
        )

        # 6) 日线覆盖
        daily = conn.execute(
            "SELECT COUNT(*) FROM stock_daily WHERE date=?", (args.date,)
        ).fetchone()[0]
        statuses.append(
            check(
                "当日日线覆盖",
                daily >= 800 if not pending_before("2300") else None,
                f"{daily} 行（阈值 800）",
            )
        )

        # 7) 11-16 新增验收点：push_log 正文（带日期，最可靠）+ 日志 + marker
        bodies = push_bodies(args.date)
        log = log_tail()
        log_is_current = args.date == today

        def report(name: str, texts: list[str], predicate, detail_ok: str, detail_bad: str) -> None:
            if not texts:
                statuses.append(check(name, None, "当日无该类推送"))
                return
            ok = predicate("\n".join(texts))
            statuses.append(check(name, ok, f"{len(texts)} 条：{detail_ok if ok else detail_bad}"))

        report(
            "09:25 竞价参考价正文",
            bodies.get("auction_0925", []),
            lambda t: "竞价参考价" in t and "T+1 不可卖" in t,
            "含参考价与 T+1 提示",
            "缺参考价或 T+1 提示",
        )
        trend = bodies.get("auction_trend", [])
        auction_text = "\n".join(bodies.get("auction_0925", []))
        if "趋势型" in auction_text and "只读复核" in auction_text:
            statuses.append(check("09:25 趋势型只读复核", True, "竞价正文含趋势型只读复核段"))
        else:
            statuses.append(
                check(
                    "09:25 趋势型只读复核",
                    True if trend else None,
                    f"独立段 {len(trend)} 条；竞价正文含只读复核={'只读复核' in auction_text}",
                )
            )
        if bodies.get("holding_plan"):
            report(
                "持仓技术退出参考",
                bodies["holding_plan"],
                lambda t: "技术退出参考（只读" in t,
                "含 MA20/ATR 只读行",
                "缺技术退出参考行",
            )
        else:
            delivered = max(analytics_presence("holding_plan", args.date),
                            delivery_presence("HoldingPlan", args.date))
            statuses.append(
                check(
                    "持仓技术退出参考（投递侧）",
                    None,
                    f"holding_plan 模板当日投递 {delivered} 条；正文不写 push_log，文案需看飞书",
                )
            )
        volume = bodies.get("auction_volume", [])
        if not volume and log_is_current:
            # P-02 走 counted/durable 投递，正文在审计 JSON 里，不写 .md。
            volume = durable_bodies(args.date, "竞价热点量能")
        if volume:
            zone_lines = sum(t.count("└ 观察池参考区间") for t in volume)
            statuses.append(
                check(
                    "P-02 观察池参考区间",
                    True if zone_lines else None,
                    f"{len(volume)} 条量能推送；区间行={zone_lines}（榜内无观察池票则为 0）",
                )
            )
        else:
            failed = re.findall(r"\[竞价\]\[P-02\].*未投递.*", log)
            delivered = max(analytics_presence("auction_volume", args.date),
                            delivery_presence("AuctionVolume", args.date))
            if failed and log_is_current:
                statuses.append(
                    check("P-02 观察池参考区间", False, f"今日 P-02 未投递：{failed[-1][:120]}")
                )
            else:
                statuses.append(
                    check(
                        "P-02 观察池参考区间",
                        None,
                        f"无 push_log 正文；auction_volume 模板当日渲染 {delivered} 条，"
                        + ("区间行需看飞书" if log_is_current else "日志无日期，历史日不判"),
                    )
                )
        report(
            "明日计划参考语义",
            bodies.get("tomorrow_plan", []),
            lambda t: "参考区间" in t
            and "非下单指令" in t
            and not any(word in t for word in ("买点", "加仓价", "目标价")),
            "参考区间+非下单指令，无买点/加仓价/目标价",
            "仍含买点/加仓价/目标价或缺免责",
        )
        if bodies.get("tomorrow_watch"):
            report(
                "R-07 日线指标行",
                bodies["tomorrow_watch"],
                lambda t: "指标: 日线(" in t,
                "逐票含指标行",
                "缺指标行",
            )
        else:
            delivered = delivery_presence("TomorrowWatch", args.date)
            statuses.append(
                check(
                    "R-07 日线指标行（投递侧）",
                    None,
                    f"TomorrowWatch 当日决策 {delivered} 条；正文不写 push_log",
                )
            )
        report(
            "突破确认参考语义",
            bodies.get("candidate_triggered", []),
            lambda t: "参考区间" in t and "非自动买入" in t,
            "含参考区间与非自动买入",
            "缺参考语义",
        )
        intraday = bodies.get("intraday_watch", [])
        if intraday:
            per_code: dict[str, int] = {}
            rx_code = re.compile(r"】\s*(\d{6})\s")
            for text in intraday:
                for code in set(rx_code.findall(text)):
                    per_code[code] = per_code.get(code, 0) + 1
            worst = max(per_code.items(), key=lambda kv: kv[1]) if per_code else ("-", 0)
            statuses.append(
                check(
                    "定向监控每日上限",
                    worst[1] <= 4,
                    f"单票最多 {worst[0]}={worst[1]} 条（上限 4）",
                )
            )
        else:
            statuses.append(check("定向监控每日上限", None, "当日无定向监控推送"))

        minute_dir = RUNTIME / "data" / "minute_review"
        markers = sorted(minute_dir.glob(f"{args.date}-*.done")) if minute_dir.is_dir() else []
        slot_logs = len(re.findall(r"\[多周期\]", log))
        # 2026-11-16：marker 不能当投递证据——当天两槽 marker 齐全但零推送
        # （10/10 MinuteData 失败，旧代码仍写 marker）。以实际正文为准。
        multi_push = [
            text for texts in bodies.values() for text in texts if "多周期只读" in text
        ]
        zero_signal = any(
            marker in log for marker in ("无共振信号", "有信号=0", "有信号=0，")
        )
        statuses.append(
            check(
                "7.4 盘中多周期槽位",
                True
                if multi_push or (markers and zero_signal)
                else (None if pending_before("1430") else False),
                f"marker={[m.name for m in markers]} 日志={slot_logs} 条 投递={len(multi_push)} 条"
                + ("（零信号）" if zero_signal and markers else ""),
            )
        )

        fundamental = RUNTIME / "data" / "fundamentals" / args.date
        cached = len(list(fundamental.glob("*.json"))) if fundamental.is_dir() else 0
        active = conn.execute(
            "SELECT COUNT(*) FROM ticket_lifecycle WHERE close_date IS NULL"
        ).fetchone()[0]
        statuses.append(
            check(
                "6.6 财务预取缓存",
                cached > 0 if not pending_before("1700") else None,
                f"缓存 {cached} 只 / 活跃票 {active} 只",
            )
        )

        members = re.findall(r"东财板块成分 (\d+) 个板块", log)
        if members and log_is_current and not pending_before("1540"):
            statuses.append(
                check(
                    "B2 东财板块成分",
                    int(members[-1]) > 0,
                    f"最近一次观察池成分板块={members[-1]}",
                )
            )
        else:
            statuses.append(check("B2 东财板块成分", None, "当日日志无观察池成分记录"))

        news = conn.execute(
            "SELECT COUNT(*) FROM news_ai_assessment WHERE date(created_at)=? "
            "AND COALESCE(target_code,'')<>''",
            (args.date,),
        ).fetchone()[0]
        cand = re.findall(
            r"candidates scope=(\w+) batches=(\d+) total=(\d+) equity=(\d+) global=(\d+)",
            log,
        )
        cand_note = (
            f"；候选 {cand[-1][0]} equity={cand[-1][3]} global={cand[-1][4]}"
            if cand
            else ""
        )
        statuses.append(
            check(
                "B1 新闻股票级评估",
                news > 0 if not pending_before("1500") else None,
                f"target_code 非空 {news} 条{cand_note}",
            )
        )

        dual = len(re.findall(r"\[票状态\]\[dual\]", log))
        statuses.append(
            check(
                "12.4.7 双读日志已移除",
                (dual == 0) if log_is_current else None,
                f"出现 {dual} 次" if log_is_current else "日志无日期，历史日不判",
            )
        )

        providers = re.findall(r"\[盘口\] 09:25 验证 provider=(\S+)", log)
        book_fail = re.findall(r"\[盘口\] 09:25 验证失败: (.{0,80})", log)
        # 09:25 是集合竞价刚结束，腾讯五档尚未生成，失败属时点问题；
        # 连续竞价（09:30 后）的桥审计成功同样能证明 capability 可用。
        bridge_ok = 0
        bridge_log = RUNTIME / "logs" / "grpc-market-server.stderr.log"
        if bridge_log.is_file():
            bridge_ok = sum(
                1
                for line in bridge_log.read_text(encoding="utf8", errors="replace").splitlines()
                if args.date in line
                and "MarketOrderBooks" in line
                and "outcome=available" in line
                and "provider=Tencent" in line
            )
        if not log_is_current or pending_before("0926"):
            book_ok: bool | None = None
        elif providers:
            book_ok = providers[-1].lower().startswith("tencent")
        elif bridge_ok > 0:
            book_ok = True
        elif book_fail:
            book_ok = False
        else:
            book_ok = False
        statuses.append(
            check(
                "09:25 OrderBook 五档验证",
                book_ok,
                f"provider={providers[-1] if providers else '无 09:25 成功行'}"
                + (f"；连续竞价成功 {bridge_ok} 次" if bridge_ok else "")
                + (f"；09:25 失败={book_fail[-1]}" if book_fail else ""),
            )
        )

        # 8) 审计脚本（有包才跑）
        audit = subprocess.run(
            [sys.executable, str(Path(__file__).resolve().parent / "ticket_decision_evidence_audit.py"),
             "--root", str(RUNTIME), "--date", args.date],
            capture_output=True,
            text=True,
        )
        audit_ok = audit.returncode == 0
        tail = (audit.stdout or audit.stderr).strip().splitlines()
        statuses.append(
            check(
                "6.9 证据审计",
                audit_ok if (not future and total > 0) else None,
                tail[-1] if tail else "无输出",
            )
        )
    finally:
        conn.close()

    if "FAIL" in statuses:
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
