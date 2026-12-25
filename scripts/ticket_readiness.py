"""Daily evidence shared by interactive acceptance and the scheduled operations check."""
import json
from pathlib import Path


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
