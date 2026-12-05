#!/usr/bin/env python3
"""Create regular and table-heavy Markdown notes for testing the editor."""

import argparse
from pathlib import Path


def prose(out, target):
    written = 0
    index = 0
    while written < target:
        index += 1
        block = (
            f"## 段落 {index}\n\n"
            "编辑几段中英混排文字：**你好**，Inkling，`Markdown`，和一段可以滚动的长正文。\n\n"
            "> A different line with a link to [CommonMark](https://commonmark.org/).\n\n"
            "- [ ] 输入中文后撤销\n- [x] 打开文件\n\n"
            "| 项目 | 状态 |\n| --- | --- |\n| 本地笔记 | 正常 |\n\n"
            "```text\nA small fenced block.\n```\n\n"
        ).encode()
        out.write(block)
        written += len(block)


def table(out, target):
    header = "# 编辑长表格\n\n| 行 | 中文备注 | Note |\n| ---: | :--- | :--- |\n".encode()
    out.write(header)
    written, index = len(header), 0
    while written < target:
        index += 1
        row = f"| {index} | 在原地编辑中双击、选字和修改内容 | **Mid-row** with `text` and symbols |\n".encode()
        out.write(row)
        written += len(row)
    out.write("\n## 表格后的段落\n\n此行保留尾随空格。  \n\n[ref]: /some/path\n".encode())


def plain(out, target):
    written = index = 0
    paragraph = (
        "这是一段中英文混排的普通正文，只包含文字和标点。记录 Markdown 编辑器打开已有文件的时间，"
        "比较输入前的准备工作和首屏布局。A local note can be opened, edited, and moved into another folder. "
        "The reading width and system font stay the same across all repetitions."
    )
    while written < target:
        index += 1
        block = f"第 {index} 段。{paragraph}\n\n".encode()
        out.write(block)
        written += len(block)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="destination directory")
    args = parser.parse_args()
    args.directory.mkdir(parents=True, exist_ok=True)
    for name, size, generate in [
        ("normal-100KiB.md", 100 * 1024, prose),
        ("normal-1MiB.md", 1024**2, prose),
        ("normal-5MiB.md", 5 * 1024**2, prose),
        ("normal-10MiB.md", 10 * 1024**2, prose),
        ("table-200KiB.md", 200 * 1024, table),
        ("table-1MiB.md", 1024**2, table),
        ("table-5MiB.md", 5 * 1024**2, table),
        ("plain-1MiB.md", 1024**2, plain),
    ]:
        path = args.directory / name
        try:
            with path.open("xb") as out:
                generate(out, size)
        except FileExistsError:
            print(f"已存在，跳过：{path}")
        else:
            print(f"{path} ({path.stat().st_size:,} bytes)")


if __name__ == "__main__":
    main()
