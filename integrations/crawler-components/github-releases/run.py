#!/usr/bin/env python3
"""Bundled example custom Fetcher component for GitHub Releases."""
import json
import re
import sys
import urllib.request


def extract_repo(repo_param: str, target_url: str) -> str:
    if repo_param and "/" in repo_param:
        return repo_param.strip().strip("/")
    m = re.search(r"github\.com/([^/]+/[^/#?]+)", target_url or "")
    if m:
        return m.group(1).removesuffix(".git")
    return ""


def main():
    payload = json.load(sys.stdin)
    target = payload.get("target") or {}
    params = payload.get("params") or {}
    repo = extract_repo(str(params.get("repo") or ""), str(target.get("url") or ""))
    if not repo:
        print(json.dumps({"statusCode": 400, "body": "", "items": [], "error": "请填写 repo（owner/repo）或 GitHub 仓库地址"}, ensure_ascii=False))
        return

    limit = max(1, min(30, int(params.get("limit") or 10)))
    api_url = f"https://api.github.com/repos/{repo}/releases?per_page={limit}"
    req = urllib.request.Request(
        api_url,
        headers={
            "Accept": "application/vnd.github+json",
            "User-Agent": "Asumi-Crawler/1.0",
        },
    )
    with urllib.request.urlopen(req, timeout=20) as resp:
        raw_text = resp.read().decode("utf-8", errors="replace")
        releases = json.loads(raw_text)

    items = []
    for rel in releases if isinstance(releases, list) else []:
        tag = rel.get("tag_name") or ""
        name = rel.get("name") or tag
        body = (rel.get("body") or "").strip()
        items.append(
            {
                "id": str(rel.get("id") or tag),
                "title": f"{repo} {name}".strip(),
                "summary": body[:180] if body else f"发布版本 {tag}",
                "content": body or f"发布版本 {tag}",
                "url": rel.get("html_url") or f"https://github.com/{repo}/releases",
                "author": (rel.get("author") or {}).get("login") or "",
                "category": "github-release",
            }
        )

    print(
        json.dumps(
            {
                "statusCode": 200,
                "finalUrl": api_url,
                "contentType": "application/json",
                "body": raw_text,
                "items": items,
            },
            ensure_ascii=False,
        )
    )


if __name__ == "__main__":
    main()
