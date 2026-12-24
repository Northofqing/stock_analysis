#!/usr/bin/env python3
"""临时 PUT 接收端：把 Windows VM 里打包好的 tdx_sh.zip / tdx_sz.zip 收到 Mac。

用法 python3 scripts/tdx_put_server.py <port> <dest_dir> [bind_ip]
默认只监听回环地址，sync_tdx_lday.sh 传入 Parallels 共享网卡地址。
"""
import os
import sys
import re
import tempfile
import zipfile
import zlib
from pathlib import Path
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


def receive(target, stream, length):
    """只发布完整、CRC 正确且属于目标市场的日线包。"""
    if not 0 < length <= 512 * 1024**2:
        raise ValueError("上传长度无效")
    market = target.stem[-2:]
    with tempfile.NamedTemporaryFile(dir=target.parent, delete=False) as output:
        tmp = Path(output.name)
    try:
        with tmp.open("wb") as output:
            remaining = length
            while remaining:
                chunk = stream.read(min(1 << 20, remaining))
                if not chunk:
                    raise ValueError("上传中断")
                output.write(chunk)
                remaining -= len(chunk)
        with zipfile.ZipFile(tmp) as archive:
            files = [f for f in archive.infolist() if f.filename != "lday/"]
            if (not files or len({f.filename for f in files}) != len(files)
                    or sum(f.file_size for f in files) > 2 * 1024**3):
                raise ValueError("压缩包内容异常")
            for f in archive.infolist():
                if (f.external_attr >> 28) == 10 or f.flag_bits & 1:
                    raise ValueError("拒绝链接或加密文件")
                if f.filename != "lday/" and (
                        not re.fullmatch(r"lday/" + market + r"[0-9]{6}\.day", f.filename)
                        or f.file_size % 32):
                    raise ValueError("市场、文件名或日线长度异常")
            if archive.testzip():
                raise ValueError("ZIP CRC 错误")
        os.replace(tmp, target)
    except (zipfile.BadZipFile, zlib.error, EOFError, NotImplementedError) as exc:
        raise ValueError("ZIP 解码失败") from exc
    finally:
        tmp.unlink(missing_ok=True)


def main() -> int:
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8911
    dest = sys.argv[2] if len(sys.argv) > 2 else os.path.expanduser("~/tdx_lday/incoming")
    os.makedirs(dest, exist_ok=True)

    class Handler(BaseHTTPRequestHandler):
        def do_PUT(self):  # noqa: N802
            if self.path not in ("/tdx_sh.zip", "/tdx_sz.zip"):
                self.send_error(404)
                return
            name = self.path[1:]
            try:
                length = int(self.headers.get("Content-Length") or 0)
                receive(Path(dest) / name, self.rfile, length)
            except (ValueError, OSError) as error:
                print(f"PUT {name} rejected {error}", flush=True)
                self.send_error(422)
                return
            print(f"PUT {name} {length} verified", flush=True)
            self.send_response(201)
            self.end_headers()
            self.wfile.write(str(length).encode())

        def do_GET(self):  # noqa: N802
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b"ok")

        def log_message(self, format, *args):  # noqa: A002 - keep to our own PUT lines
            pass

    host = sys.argv[3] if len(sys.argv) > 3 else "127.0.0.1"
    ThreadingHTTPServer((host, port), Handler).serve_forever()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
