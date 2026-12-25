"""Daily evidence shared by interactive acceptance and the scheduled operations check."""
import json
import re
from datetime import date, datetime
from pathlib import Path
from zoneinfo import ZoneInfo

SHANGHAI = ZoneInfo("Asia/Shanghai")


def board_coverage(data_dir: Path, day: str) -> tuple[bool, str]:
    """Only the confirmed list belongs to this rebuild. The snapshot also holds older boards."""
    path = data_dir / "board_coverage" / f"{day}.json"
    try:
        obj = json.loads(path.read_bytes())
        if obj["date"] != day:
            return False, "归档日期不符"
        rows, total, failed, snapshot = (obj[k] for k in ("confirmed", "total", "failed", "snapshot_rows"))
        if not isinstance(rows, list) or any(type(v) is not int or v < 0 for v in (total, failed, snapshot)):
            return False, "归档字段无效"
        confirmed = len(rows)
        required = (total * 85 + 99) // 100
        detail = f"确认 {confirmed}/{total}，至少 {required} 个（85%）"
        if confirmed + failed != total:
            return False, f"{detail}，成功与失败计数不符"
        if total < 10:
            return False, f"{detail}，榜单不足 10 个"
        if confirmed < required:
            return False, detail
        names, codes = set(), set()
        members = 0
        for row in rows:
            if not isinstance(row, list) or len(row) != 3:
                return False, f"{detail}，板块格式无效"
            name, code, count = row
            if (not all(isinstance(v, str) and v.strip() for v in (name, code))
                    or type(count) is not int or count <= 0):
                return False, f"{detail}，板块标识或成分数无效"
            if name in names or code in codes:
                return False, f"{detail}，板块重复"
            names.add(name)
            codes.add(code)
            members += count
        if snapshot < members:
            return False, f"{detail}，快照行数少于已确认成分数"
        return True, detail
    except FileNotFoundError:
        return False, "缺少当日板块归档"
    except (OSError, ValueError, TypeError, KeyError):
        return False, "板块归档无法读取或格式无效"


def monitor_log(root: Path) -> Path:
    """The service may run manually or via launchd. Prefer the most recent live log."""
    logs = root / "logs"
    candidates = (p for pattern in ("monitor-manual.log", "monitor-manual-*.log", "monitor-*.stderr.log")
                  for p in logs.glob(pattern) if p.is_file())
    return max(candidates, key=lambda p: p.stat().st_mtime_ns, default=logs / "monitor-manual.log")


def tail_lines(path: Path, limit: int):
    """Read a bounded tail, skipping a partial first line."""
    with path.open("rb") as handle:
        start = max(0, handle.seek(0, 2) - limit)
        handle.seek(max(0, start - 1))
        if start and handle.read(1) != b"\n":
            handle.readline()
        yield from handle


def today_evidence(path: Path, day: date) -> str:
    """Undated [HH:MM:SS] lines can only support the active day, after the last midnight."""
    if not path.is_file() or datetime.fromtimestamp(path.stat().st_mtime, SHANGHAI).date() != day:
        return ""
    tags = tuple(k.encode() for k in ("[多周期]", "[盘口] 09:25", "[票状态][dual]",
                                      "[竞价][P-02]", "candidates scope="))
    kept = []
    last_hour = 0
    for line in tail_lines(path, 64 * 1024 * 1024):
        if line[:1] != b"[" or line[3:4] != b":" or not line[1:3].isdigit():
            continue
        hour = int(line[1:3])
        if last_hour - hour >= 12:
            kept.clear()
        last_hour = hour
        if any(tag in line for tag in tags):
            kept.append(line)
    return b"".join(kept).decode("utf-8", "replace")


def book_observations(log: Path, day: date) -> int:
    """Count dated source observations, not arbitrary occurrences of a date in a log message."""
    if not log.is_file():
        return 0
    count = 0
    with log.open("rb") as handle:
        for line in handle:
            if b"[MarketOrderBooks]" not in line or b"outcome=available provider=Tencent " not in line:
                continue
            match = re.search(rb"\bsource_at=(\S+)", line)
            if not match:
                continue
            try:
                source = datetime.fromisoformat(match[1].decode("ascii").replace("Z", "+00:00"))
            except ValueError:
                continue
            if source.tzinfo is None:
                continue
            local = source.astimezone(SHANGHAI)
            minute = local.hour * 60 + local.minute
            if local.date() == day and (570 <= minute <= 690 or 780 <= minute <= 900):
                count += 1
    return count
