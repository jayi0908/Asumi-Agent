#!/usr/bin/env python3
"""Bundled example custom Processor/Formatter component."""
import json
import sys
from urllib.parse import urlparse


def main():
    payload = json.load(sys.stdin)
    params = payload.get("params") or {}
    items = payload.get("items") or []
    badge = str(params.get("badge") or "").strip()
    append_domain = params.get("appendSourceDomain", True) is not False

    out = []
    for item in items:
        title = str(item.get("title") or "").strip()
        if badge and title and not title.startswith(badge):
            title = f"{badge} {title}"
        content = str(item.get("content") or item.get("summary") or "").strip()
        url = str(item.get("url") or "").strip()
        if append_domain:
            host = urlparse(url).netloc if url else ""
            meta_line = f"字数：约 {len(content)} 字"
            if host:
                meta_line = f"来源域名：{host} · {meta_line}"
            if content and not content.startswith("来源域名："):
                content = f"{meta_line}\n\n{content}"
        item["title"] = title
        item["content"] = content
        out.append(item)

    print(json.dumps({"items": out}, ensure_ascii=False))


if __name__ == "__main__":
    main()
