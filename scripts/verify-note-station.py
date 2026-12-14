#!/usr/bin/env python3
"""通过本机终端运行 Notora 的群晖专用笔记本验收。"""

import argparse
import getpass
import json
import subprocess
import sys
import warnings
from pathlib import Path
from urllib.parse import urlsplit

ROOT = Path(__file__).resolve().parents[1]
SUITE = "write_dispatch::nas_acceptance::"
READ_RELEASES = SUITE + "dedicated_nas_read_server_releases"
WRITE_TAGS = SUITE + "path_tags::dedicated_nas_verify_path_tags"


def test_command(case):
    build = subprocess.run(
        ["cargo", "test", "--offline", "-p", "notora-sync", "--lib", "--no-run",
         "--message-format=json-render-diagnostics"],
        cwd=ROOT, stdout=subprocess.PIPE, check=True,
    )
    for line in build.stdout.splitlines():
        artifact = json.loads(line)
        if (artifact["reason"] == "compiler-artifact"
                and artifact["target"]["name"] == "notora_sync"
                and artifact["profile"]["test"] and artifact["executable"]):
            command = [artifact["executable"], "--ignored", "--exact", case]
            listing = subprocess.check_output([*command, "--list"], text=True)
            if f"{case}: test" in listing.splitlines():
                return [*command, "--nocapture", "--test-threads=1"]
    raise SystemExit("未找到指定的验收用例，请检查当前工作区。")


def connection_settings(write):
    server = input("DSM HTTPS 地址（不含账号或密码） ").strip()
    endpoint = urlsplit(server)
    if (endpoint.scheme != "https" or not endpoint.hostname or endpoint.username is not None
            or endpoint.query or endpoint.fragment):
        raise SystemExit("请使用不含登录信息、查询参数或片段的 HTTPS 地址。")
    account = input("DSM 账号 ").strip()
    notebook = input("专用测试笔记本 ID 或唯一名称 ").strip()
    if not account or not notebook:
        raise SystemExit("必须指定账号和专用测试笔记本。")
    if write:
        print(f"将在「{notebook}」新建并保留一篇合成笔记，添加普通标签和路径标签，再移除路径标签。")
        if input("确认这是专用测试笔记本并允许写入，请输入 WRITE ") != "WRITE":
            raise SystemExit("已取消，未连接 NAS。")
    with warnings.catch_warnings():
        warnings.simplefilter("error", getpass.GetPassWarning)
        password = getpass.getpass("密码 ")
        if not password:
            raise SystemExit("密码不能为空。")
        otp = getpass.getpass("一次性验证码（不需要时直接回车） ")
    return dict(server=server, account=account, notebook=notebook, password=password, otp=otp)


def main():
    parser = argparse.ArgumentParser(description="默认只读核对专用笔记本和服务器版本。")
    parser.add_argument("--write-test", metavar="DIR", type=Path,
                        help="新建一篇合成笔记验收路径标签。DIR 为本机专用记录目录。")
    journal = parser.parse_args().write_test
    if not sys.stdin.isatty():
        parser.error("请从交互式终端运行，勿通过命令行或管道传入登录信息。")
    if journal is not None:
        journal = journal.expanduser().resolve()
        journal.mkdir(mode=0o700, parents=True, exist_ok=True)
        if journal.stat().st_mode & 0o077:
            parser.error("请指定仅当前用户可访问的验收记录目录。")
        if (journal / "path-tags").exists():
            parser.error("此目录已有路径标签验收记录，请先核对，避免重复创建。")
    command = test_command(WRITE_TAGS if journal else READ_RELEASES)
    settings = connection_settings(write=journal is not None)
    return subprocess.run(command, cwd=journal or ROOT, input=json.dumps(settings).encode()).returncode


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (KeyboardInterrupt, EOFError, getpass.GetPassWarning):
        sys.exit("输入中断或终端无法隐藏输入，已停止。")
    except (OSError, ValueError, subprocess.CalledProcessError):
        sys.exit("无法准备或执行验收，请检查地址、构建输出和本机记录目录。")
