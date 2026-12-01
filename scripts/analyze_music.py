#!/usr/bin/env python3
"""Local music MIR analysis, optional audio fingerprint lookup, synced lyrics, and memory cache.

Sub-modes:
  --mode analyze --path <audio_file> [--cache <json>] [--refresh] [--note <text>]
  --mode lyrics  --title <name> --artist <artist> [--album <album>] [--position <sec>] [--embedded-lyrics <text>] [--cache <json>]
  --mode note    --key <track_key> --note <text> [--cache <json>]

Always emits a single UTF-8 JSON object to stdout.
"""
from __future__ import annotations

import argparse
import base64
from concurrent.futures import ThreadPoolExecutor, as_completed
import hashlib
import html
import io
import json
import os
import re
import shutil
import subprocess
import time
import unicodedata
import urllib.error
import urllib.parse
import urllib.request
import warnings
from pathlib import Path
from typing import Any

warnings.filterwarnings("ignore")

LRCLIB_USER_AGENT = "Asumi-Agent/0.1 (companion-music)"
BROWSER_UA = (
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 "
    "(KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36"
)
LYRICS_CACHE_VERSION = 3
SAMPLE_RATE = 22050
MAX_ANALYZE_SECS = 240

MAJOR_PROFILE = [6.35, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88]
MINOR_PROFILE = [6.33, 2.68, 3.52, 5.38, 2.60, 3.53, 2.54, 4.75, 3.98, 2.69, 3.34, 3.17]
PITCH_NAMES = ["C", "C#", "D", "Eb", "E", "F", "F#", "G", "Ab", "A", "Bb", "B"]
LRC_LINE_RE = re.compile(r"^\[(\d{1,3}):(\d{2})(?:[.:](\d{1,3}))?\]\s*(.*)$")


def fmt_mmss(sec: float | None) -> str:
    if sec is None or sec < 0:
        return "0:00"
    total = int(round(sec))
    return f"{total // 60}:{total % 60:02d}"


def load_cache(cache_path: Path | None) -> dict[str, Any]:
    if not cache_path or not cache_path.is_file():
        return {"entries": {}}
    try:
        data = json.loads(cache_path.read_text(encoding="utf-8"))
        if isinstance(data, dict) and isinstance(data.get("entries"), dict):
            return data
    except Exception:
        pass
    return {"entries": {}}


def save_cache(cache_path: Path | None, data: dict[str, Any]) -> None:
    if not cache_path:
        return
    cache_path.parent.mkdir(parents=True, exist_ok=True)
    tmp = cache_path.with_suffix(".tmp")
    tmp.write_text(json.dumps(data, ensure_ascii=False, indent=2), encoding="utf-8")
    os.replace(tmp, cache_path)


def file_cache_key(path: Path) -> str:
    st = path.stat()
    h = hashlib.sha256()
    h.update(str(st.st_size).encode("utf-8"))
    with path.open("rb") as fh:
        h.update(fh.read(256 * 1024))
    return f"file::{h.hexdigest()[:16]}"


def track_cache_key(title: str, artist: str) -> str:
    t = unicodedata.normalize("NFC", title or "").strip().lower()
    a = unicodedata.normalize("NFC", artist or "").strip().lower()
    return f"track::{t}::{a}"


def find_entry_by_key_or_query(cache: dict[str, Any], key_or_query: str) -> tuple[str, dict[str, Any]]:
    entries = cache.setdefault("entries", {})
    raw = unicodedata.normalize("NFC", key_or_query).strip()
    if raw in entries:
        return raw, entries[raw]
    # Direct file path match
    candidate = Path(key_or_query)
    if candidate.is_file():
        k = file_cache_key(candidate)
        return k, entries.setdefault(k, {"title": unicodedata.normalize("NFC", candidate.stem), "notes": []})
    # Normalized title / "title — artist" lookup
    if " — " in raw:
        t, a = [p.strip() for p in raw.split(" — ", 1)]
        k = track_cache_key(t, a)
        return k, entries.setdefault(k, {"title": t, "artist": a, "notes": []})
    low = raw.lower()
    for k, entry in entries.items():
        et = unicodedata.normalize("NFC", str(entry.get("title") or "")).lower()
        ef = unicodedata.normalize("NFC", str(entry.get("file") or "")).lower()
        if low and (et == low or ef == low or low in et):
            return k, entry
    k = track_cache_key(raw, "")
    return k, entries.setdefault(k, {"title": raw, "notes": []})


def append_note(entry: dict[str, Any], note: str | None) -> None:
    clean = (note or "").strip()
    if not clean:
        return
    stamp = time.strftime("%Y-%m-%d")
    item = f"[{stamp}] {clean}"
    notes = entry.setdefault("notes", [])
    if clean not in notes and item not in notes:
        notes.append(item)
        if len(notes) > 20:
            del notes[:-20]


def http_get_json(url: str, timeout: float = 4.0) -> Any:
    req = urllib.request.Request(url, headers={"User-Agent": LRCLIB_USER_AGENT})
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return json.loads(resp.read().decode("utf-8", "replace"))


def parse_lrc(synced_text: str) -> list[tuple[float, str]]:
    rows: list[tuple[float, str]] = []
    for raw in synced_text.splitlines():
        m = LRC_LINE_RE.match(raw.strip())
        if not m:
            continue
        mins = int(m.group(1))
        secs = int(m.group(2))
        frac_str = m.group(3) or "0"
        frac = int(frac_str) / (10 ** len(frac_str))
        ts = mins * 60.0 + secs + frac
        lyric = m.group(4).strip()
        if lyric:
            rows.append((ts, lyric))
    rows.sort(key=lambda r: r[0])
    return rows


def build_lyrics_excerpt(lines: list[str], limit: int = 26) -> str:
    cleaned: list[str] = []
    for line in lines:
        s = line.strip()
        if s:
            cleaned.append(s)
    if len(cleaned) <= limit:
        return "\n".join(cleaned)
    head = cleaned[: limit - 4]
    tail = cleaned[-4:]
    return "\n".join(head + [f"……（中间省略 {len(cleaned) - limit} 行）……"] + tail)


_LRC_TIME_RE = re.compile(r"\[(\d{1,3}):(\d{1,2})(?:[.:](\d{1,3}))?\]")
_LRC_OFFSET_RE = re.compile(r"\[offset:\s*([+-]?\d+)\s*\]", re.IGNORECASE)
_LRC_INLINE_TIMING_RE = re.compile(r"<(?:\d+,\d+|\d{1,2}:\d{2}(?:[.:]\d{1,3})?)>")
_LRCX_META_LINE_RE = re.compile(r"\[(?:tt|tr|tl|romaji|furigana|kana|bg)(?::[^\]]*)?\]", re.IGNORECASE)
_LRC_CREDIT_RE = re.compile(
    r"^(?:作词|作曲|编曲|填词|原唱|翻唱|制作人|音乐制作|制作|监制|出品人|出品|录音|混音|母带|和声|"
    r"吉他|贝斯|鼓|键盘|企划|统筹|视觉|封面|视频|推广|发行|鸣谢|[^\s:：]{1,4}实录|词|曲|OP|SP)\s*[:：]",
    re.IGNORECASE,
)
_INSTRUMENTAL_PATTERNS = (
    "纯音乐，请欣赏",
    "纯音乐,请欣赏",
    "没有填词的纯音乐",
    "此歌曲为没有填词",
    "该歌曲为纯音乐",
    "暂无歌词",
    "无歌词",
    "instrumental",
    "no lyrics",
)
_ARTIST_SEP_RE = re.compile(r"\s*(?:[、/／&×,，;；\-]|\bfeat\b\.?|\bft\b\.?)\s*", re.IGNORECASE)
_UNKNOWN_ARTISTS = frozenset({"unknown", "unknown artist", "未知艺人", "未知歌手", "群星", "various artists", "va"})
_TRACK_NUM_PREFIX_RE = re.compile(r"^(?:\d{1,2}[._\-\s]+|track\s*\d{1,2}\s*[-._]?\s*)", re.IGNORECASE)
_AUDIO_EXT_RE = re.compile(r"\.(?:mp3|flac|wav|m4a|aac|ogg|ape|alac)$", re.IGNORECASE)
_NOISE_TAG_RE = re.compile(
    r"(?:[\[\(【（]\s*(?:320k|128k|flac|hi-?res|无损|高清|超清|4k|8k|1080p|official\s*(?:mv|video|audio)|"
    r"官方(?:mv|版|音频)?|完整版|歌词版|中字|双语|动态歌词)\s*[\]\)】）])|"
    r"(?:[\s_\-–—|·]*(?:哔哩哔哩(?:_bilibili)?|bilibili(?:\.com)?|youtube(?:\s+music)?|网易云音乐|qq音乐|酷狗音乐)\s*$)",
    re.IGNORECASE,
)
_COMPACT_RE = re.compile(r"[\s\-–—|·_/、,，;；:：'\"“”‘’（）()【】\[\]「」『』《》.!?！？]+")


def _compact(text: str) -> str:
    return _COMPACT_RE.sub("", unicodedata.normalize("NFC", str(text or "")).lower())


def _has_kana(text: str) -> bool:
    return any("\u3040" <= ch <= "\u30ff" for ch in text)


def _name_matches(candidate: str, wanted: str) -> bool:
    a = re.sub(r"\s+", "", unicodedata.normalize("NFC", str(candidate or "")).lower())
    b = re.sub(r"\s+", "", unicodedata.normalize("NFC", str(wanted or "")).lower())
    if not a or not b:
        return False
    if a in b or b in a:
        return True
    parts_a = [re.sub(r"\s+", "", p) for p in _ARTIST_SEP_RE.split(str(candidate or "").lower()) if p.strip()]
    parts_b = [re.sub(r"\s+", "", p) for p in _ARTIST_SEP_RE.split(str(wanted or "").lower()) if p.strip()]
    return any(pa == pb or (len(pa) >= 2 and len(pb) >= 2 and (pa in pb or pb in pa)) for pa in parts_a for pb in parts_b)


def clean_music_query(title: str, artist: str) -> tuple[str, str, list[tuple[str, str]]]:
    """Clean dirty imported MP3 titles/artists and generate ordered `(title, artist)` search pairs."""
    raw_title = unicodedata.normalize("NFC", title or "").strip()
    raw_artist = unicodedata.normalize("NFC", artist or "").strip()
    if raw_artist.lower() in _UNKNOWN_ARTISTS:
        raw_artist = ""

    cleaned = _AUDIO_EXT_RE.sub("", raw_title).strip()
    cleaned = _TRACK_NUM_PREFIX_RE.sub("", cleaned).strip()
    cleaned = _NOISE_TAG_RE.sub("", cleaned).strip()
    if len(_compact(cleaned)) < 2:
        cleaned = raw_title

    pairs: list[tuple[str, str]] = []

    def add_pair(t: str, a: str) -> None:
        t, a = t.strip(), a.strip()
        if not t:
            return
        if (t, a) not in pairs:
            pairs.append((t, a))

    add_pair(cleaned, raw_artist)
    if cleaned != raw_title:
        add_pair(raw_title, raw_artist)

    # Imported MP3s often stuff "Artist - Title" or "Title - Artist" into Title with empty Artist.
    if not raw_artist:
        m = re.split(r"\s+[-–—]\s+", cleaned, maxsplit=1)
        if len(m) == 2 and len(_compact(m[0])) >= 2 and len(_compact(m[1])) >= 2:
            add_pair(m[0], m[1])
            add_pair(m[1], m[0])
        m2 = re.match(r"^[【\[]([^】\]]+)[】\]]\s*(.+)$", cleaned)
        if m2 and len(_compact(m2.group(2))) >= 2:
            add_pair(m2.group(2), m2.group(1))
            add_pair(m2.group(2), "")

    # Strip parenthetical suffixes like "(英文版)" or "(Cover)" as a broader fallback.
    no_paren = re.sub(r"\s*[\(（][^\)）]{1,30}[\)）]\s*$", "", cleaned).strip()
    if no_paren and no_paren != cleaned and len(_compact(no_paren)) >= 2:
        add_pair(no_paren, raw_artist)

    return cleaned, raw_artist, pairs


def sanitize_and_parse_lrc(raw_text: str) -> tuple[list[tuple[float, str]], str, bool]:
    """Parse `.lrc` / `.lrcx`, strip credits & translation/karaoke tags, detect instrumentals,
    and return `(parsed_lines, canonical_lrc, is_instrumental)`."""
    if not raw_text:
        return [], "", False
    text = html.unescape(raw_text).replace("\r\n", "\n").replace("\r", "\n")

    offset_sec = 0.0
    m_off = _LRC_OFFSET_RE.search(text)
    if m_off:
        try:
            offset_sec = int(m_off.group(1)) / 1000.0
        except Exception:
            offset_sec = 0.0

    rows: list[tuple[float, str]] = []
    seen_ts: set[int] = set()
    for line in text.splitlines():
        s = line.strip()
        if not s:
            continue
        if _LRCX_META_LINE_RE.search(s):
            continue
        stamps = list(_LRC_TIME_RE.finditer(s))
        if not stamps:
            continue
        body = s[stamps[-1].end():].strip()
        body = _LRC_INLINE_TIMING_RE.sub("", body).strip()
        if body and _LRC_CREDIT_RE.match(body):
            continue
        for st in stamps:
            mm = int(st.group(1))
            ss = int(st.group(2))
            frac = st.group(3)
            # LyricsKit (灵动歌词 / LyricsX): delayedPosition = position + offset_ms / 1000.0,
            # so a line stamped at raw_sec triggers at position = raw_sec - offset_sec.
            sec = mm * 60 + ss + (int(frac) / (10 ** len(frac)) if frac else 0.0) - offset_sec
            sec = max(0.0, sec)
            # In bilingual `.lrcx`, a second line at the exact same millisecond is often a translation.
            ts_ms = int(round(sec * 1000))
            if ts_ms in seen_ts and body:
                continue
            seen_ts.add(ts_ms)
            rows.append((sec, body))

    rows.sort(key=lambda item: item[0])
    non_empty = [t.lower() for _, t in rows if t]
    if non_empty and len(non_empty) <= 3 and all(any(p in t for p in _INSTRUMENTAL_PATTERNS) for t in non_empty):
        return [], "", True

    canonical_lines = []
    for sec, body in rows:
        mins = int(sec // 60)
        rem = sec - mins * 60
        canonical_lines.append(f"[{mins:02d}:{rem:05.2f}] {body}".rstrip())
    return rows, "\n".join(canonical_lines), False


def find_local_lrc_file(
    raw_title: str,
    raw_artist: str,
    cleaned_title: str = "",
    cleaned_artist: str = "",
    track_path: str = "",
) -> tuple[str, str, str, int]:
    """Check sidecar `.lrcx`/`.lrc` next to the audio file, plus 灵动歌词 (App Group) & LyricsX folders.
    Returns `(raw_content, source_label, matched_file_path, matched_mtime_ns)`."""
    if track_path:
        p = Path(track_path)
        for ext in (".lrcx", ".lrc"):
            sidecar = p.with_suffix(ext)
            if sidecar.is_file():
                try:
                    mtime_ns = sidecar.stat().st_mtime_ns
                    return sidecar.read_text(encoding="utf-8", errors="ignore"), "local-sidecar", str(sidecar), mtime_ns
                except Exception:
                    pass

    rt = unicodedata.normalize("NFC", raw_title or "").strip()
    ra = unicodedata.normalize("NFC", raw_artist or "").strip()
    ct_raw = unicodedata.normalize("NFC", cleaned_title or rt).strip()
    ca_raw = unicodedata.normalize("NFC", cleaned_artist or ra).strip()
    c_title = _compact(ct_raw) or _compact(rt)
    c_artist = _compact(ca_raw) or _compact(ra)
    if len(c_title) < 2:
        return "", "", "", 0

    # Build exact 灵动歌词 filename stems: `<Title> - <Artist>` (including `<Title> - ` when artist is empty,
    # and `/` -> `:` POSIX filename escaping used by macOS / Dynamic Lyrics).
    exact_stems: set[str] = set()
    for t_cand, a_cand in ((rt, ra), (ct_raw, ca_raw)):
        if not t_cand:
            continue
        t_colon = t_cand.replace("/", ":")
        a_colon = a_cand.replace("/", ":")
        exact_stems.add(f"{t_cand} - {a_cand}".lower())
        exact_stems.add(f"{t_colon} - {a_colon}".lower())
        if not a_cand:
            exact_stems.add(t_cand.lower())
            exact_stems.add(t_colon.lower())

    home = Path.home()
    dirs = [
        (home / "Library/Group Containers/NAC5X5LCW4.com.bing.lyrics/lyrics", "dynamic-lyrics", 30),
        (home / "Library/Group Containers/NAC5X5LCW4.com.bing.lyrics/Documents", "dynamic-lyrics-doc", 20),
        (home / "Library/Containers/com.bing.lyrics/Data/Documents", "dynamic-lyrics-sandbox", 10),
        (home / "Music/LyricsX", "lyricsx-local", 5),
    ]
    best_rank = (-1, -1)
    best_content = ""
    best_src = ""
    best_path = ""
    best_mtime = 0

    for d, src_label, dir_bonus in dirs:
        if not d.is_dir():
            continue
        try:
            entries = list(d.iterdir())
        except OSError:
            continue
        for f in entries:
            if f.suffix.lower() not in (".lrcx", ".lrc") or not f.is_file():
                continue
            stem_nfc = unicodedata.normalize("NFC", f.stem)
            stem_lower = stem_nfc.lower()

            score = 0
            if stem_lower in exact_stems:
                score = 220 + dir_bonus
            else:
                parts = stem_nfc.split(" - ", 1)
                f_title = parts[0].strip()
                f_artist = parts[1].strip() if len(parts) == 2 else ""
                c_ft = _compact(f_title)
                if not c_ft:
                    continue
                if c_ft == c_title or c_ft == _compact(rt):
                    if c_artist:
                        if f_artist and _name_matches(f_artist.replace(":", "/"), ra or ca_raw):
                            score = 180 + dir_bonus
                        elif not f_artist:
                            score = 140 + dir_bonus
                        else:
                            # Different artist with same title — skip so we don't pick a wrong cover.
                            continue
                    else:
                        score = 175 + dir_bonus if not f_artist else 150 + dir_bonus
                elif not f_artist and c_title in c_ft and len(c_title) >= 3:
                    score = 100 + dir_bonus
                else:
                    continue

            try:
                mtime_ns = f.stat().st_mtime_ns
            except OSError:
                mtime_ns = 0
            rank = (score, mtime_ns)
            if rank > best_rank:
                try:
                    content = f.read_text(encoding="utf-8", errors="ignore")
                except Exception:
                    continue
                best_rank = rank
                best_content = content
                best_src = src_label
                best_path = str(f)
                best_mtime = mtime_ns

    return best_content, best_src, best_path, best_mtime


def lyric_http_get_json(url: str, *, referer: str | None = None, deadline: float | None = None) -> Any:
    """Direct-first HTTP JSON GET with one system-proxy fallback (avoids VPN stalls on CN lyric APIs)."""
    headers = {"User-Agent": BROWSER_UA}
    if referer:
        headers["Referer"] = referer
    req = urllib.request.Request(url, headers=headers)
    now = time.monotonic()
    if deadline is None:
        deadline = now + 5.5
    timeout = max(0.5, min(4.5, deadline - now))
    raw_bytes: bytes | None = None
    direct_err: Exception | None = None
    try:
        direct_opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        with direct_opener.open(req, timeout=timeout) as resp:
            raw_bytes = resp.read()
    except Exception as exc:
        direct_err = exc

    if direct_err is not None:
        status = getattr(direct_err, "code", None)
        if status in (401, 403, 404, 429, 503):
            return None
        left = deadline - time.monotonic()
        if left < 0.5:
            return None
        try:
            with urllib.request.urlopen(req, timeout=min(4.0, left)) as resp:
                raw_bytes = resp.read()
        except Exception:
            return None

    if not raw_bytes:
        return None
    text = raw_bytes.decode("utf-8", "replace").strip()
    if not text.startswith(("{", "[")):
        s_idx, e_idx = text.find("("), text.rfind(")")
        if s_idx != -1 and e_idx > s_idx:
            text = text[s_idx + 1:e_idx]
    try:
        return json.loads(text)
    except Exception:
        return None


def _score_candidate(
    cand_title: str,
    cand_artist: str,
    cand_dur: float | None,
    want_title: str,
    want_artist: str,
    want_dur: float | None,
) -> float:
    ct, wt = _compact(cand_title), _compact(want_title)
    score = 0.0
    if ct and wt:
        if ct == wt:
            score += 45.0
        elif wt in ct or ct in wt:
            score += 28.0
        else:
            score -= 10.0
    if want_artist:
        if _name_matches(cand_artist, want_artist):
            score += 35.0
        else:
            score -= 22.0
    if want_dur and want_dur > 0 and cand_dur and cand_dur > 0:
        diff = abs(cand_dur - want_dur)
        if diff <= 4.0:
            score += 25.0
        elif diff <= 12.0:
            score += 12.0
        elif diff > 25.0:
            score -= 20.0
    return score


def _fetch_provider_lrclib(
    pairs: list[tuple[str, str]], album: str, duration: float | None, deadline: float
) -> tuple[str, str, float, bool] | None:
    title, artist = pairs[0]
    dur_val = float(duration) if duration is not None and duration > 0 else None
    item: dict[str, Any] | None = None

    if title and artist:
        base_params: dict[str, str] = {"track_name": title, "artist_name": artist}
        if dur_val is not None:
            base_params["duration"] = str(int(round(dur_val)))
        attempts = [{**base_params, "album_name": album}, base_params] if album else [base_params]
        for params in attempts:
            cand = lyric_http_get_json(
                f"https://lrclib.net/api/get?{urllib.parse.urlencode(params)}", deadline=deadline
            )
            if isinstance(cand, dict) and (cand.get("syncedLyrics") or cand.get("instrumental")):
                item = cand
                break

    if item is None:
        best_sc = -999.0
        for q_title, q_artist in pairs[:2]:
            q_str = f"{q_title} {q_artist}".strip()
            results = lyric_http_get_json(
                f"https://lrclib.net/api/search?{urllib.parse.urlencode({'q': q_str})}", deadline=deadline
            )
            if not isinstance(results, list):
                continue
            for cand in results:
                if not isinstance(cand, dict) or not cand.get("syncedLyrics"):
                    continue
                sc = _score_candidate(
                    cand.get("trackName") or "",
                    cand.get("artistName") or "",
                    float(cand["duration"]) if cand.get("duration") else None,
                    q_title,
                    q_artist,
                    dur_val,
                )
                if sc > best_sc:
                    best_sc = sc
                    item = cand
            if item is not None and best_sc >= 20:
                break

    if not item:
        return None
    if item.get("instrumental") and not item.get("syncedLyrics"):
        return ("lrclib", "", 60.0, True)
    raw = str(item.get("syncedLyrics") or "")
    if not raw:
        return None
    sc = _score_candidate(
        item.get("trackName") or title,
        item.get("artistName") or artist,
        float(item["duration"]) if item.get("duration") else dur_val,
        title,
        artist,
        dur_val,
    )
    return ("lrclib", raw, sc, False)


def _fetch_provider_qq(
    pairs: list[tuple[str, str]], duration: float | None, deadline: float
) -> tuple[str, str, float, bool] | None:
    dur_val = float(duration) if duration is not None and duration > 0 else None
    for q_title, q_artist in pairs[:2]:
        q = urllib.parse.quote(f"{q_title} {q_artist}".strip())
        search = lyric_http_get_json(
            f"https://c.y.qq.com/soso/fcgi-bin/client_search_cp?w={q}&format=json&n=8&p=1&cr=1&aggr=1",
            referer="https://y.qq.com/",
            deadline=deadline,
        )
        songs = (((search or {}).get("data") or {}).get("song") or {}).get("list") or []
        best_song = None
        best_sc = -999.0
        for song in songs:
            singers = "/".join(str(s.get("name") or "") for s in (song.get("singer") or []))
            sc = _score_candidate(
                song.get("songname") or "",
                singers,
                float(song["interval"]) if song.get("interval") else None,
                q_title,
                q_artist,
                dur_val,
            )
            if sc > best_sc:
                best_sc = sc
                best_song = song
        if not best_song or not best_song.get("songmid") or best_sc < 10:
            continue
        mid = best_song["songmid"]
        payload = lyric_http_get_json(
            f"https://c.y.qq.com/lyric/fcgi-bin/fcg_query_lyric_new.fcg?songmid={mid}&format=json&nobase64=1&g_tk=5381",
            referer="https://y.qq.com/",
            deadline=deadline,
        )
        raw = str((payload or {}).get("lyric") or "")
        if raw:
            return ("qq", raw, best_sc, False)
    return None


def _fetch_provider_netease(
    pairs: list[tuple[str, str]], duration: float | None, deadline: float
) -> tuple[str, str, float, bool] | None:
    dur_val = float(duration) if duration is not None and duration > 0 else None
    for q_title, q_artist in pairs[:2]:
        q = urllib.parse.quote(f"{q_title} {q_artist}".strip())
        search = lyric_http_get_json(
            f"https://music.163.com/api/cloudsearch/pc?s={q}&type=1&offset=0&limit=8",
            referer="https://music.163.com/",
            deadline=deadline,
        )
        songs = ((search or {}).get("result") or {}).get("songs") or []
        best_song = None
        best_sc = -999.0
        for song in songs:
            ar_list = song.get("ar") or song.get("artists") or []
            singers = "/".join(str(a.get("name") or "") for a in ar_list)
            dt_ms = song.get("dt") or song.get("duration") or 0
            sc = _score_candidate(
                song.get("name") or "",
                singers,
                (float(dt_ms) / 1000.0) if dt_ms else None,
                q_title,
                q_artist,
                dur_val,
            )
            if sc > best_sc:
                best_sc = sc
                best_song = song
        if not best_song or not best_song.get("id") or best_sc < 10:
            continue
        sid = best_song["id"]
        payload = lyric_http_get_json(
            f"https://music.163.com/api/song/lyric?id={sid}&lv=-1&kv=-1&tv=-1",
            referer="https://music.163.com/",
            deadline=deadline,
        )
        raw = str(((payload or {}).get("lrc") or {}).get("lyric") or "")
        if raw:
            return ("netease", raw, best_sc, False)
    return None


def _fetch_provider_kugou(
    pairs: list[tuple[str, str]], duration: float | None, deadline: float
) -> tuple[str, str, float, bool] | None:
    dur_val = float(duration) if duration is not None and duration > 0 else None
    for q_title, q_artist in pairs[:2]:
        q = urllib.parse.quote(f"{q_title} {q_artist}".strip())
        search = lyric_http_get_json(
            f"http://mobilecdn.kugou.com/api/v3/search/song?format=json&keyword={q}&page=1&pagesize=8&showtype=1",
            deadline=deadline,
        )
        songs = ((search or {}).get("data") or {}).get("info") or []
        best_song = None
        best_sc = -999.0
        for song in songs:
            sc = _score_candidate(
                song.get("songname") or song.get("filename") or "",
                song.get("singername") or "",
                float(song["duration"]) if song.get("duration") else None,
                q_title,
                q_artist,
                dur_val,
            )
            if sc > best_sc:
                best_sc = sc
                best_song = song
        if not best_song or not best_song.get("hash") or best_sc < 10:
            continue
        hsh = best_song["hash"]
        dur_ms = int(float(best_song.get("duration") or dur_val or 0) * 1000)
        ksearch = lyric_http_get_json(
            f"http://krcs.kugou.com/search?ver=1&man=yes&client=mobi&keyword=&duration={dur_ms}&hash={hsh}&album_audio_id=",
            deadline=deadline,
        )
        cands = (ksearch or {}).get("candidates") or []
        if not cands:
            continue
        cid, accesskey = cands[0].get("id"), cands[0].get("accesskey")
        if not cid or not accesskey:
            continue
        kdl = lyric_http_get_json(
            f"http://lyrics.kugou.com/download?ver=1&client=pc&id={cid}&accesskey={accesskey}&fmt=lrc&charset=utf8",
            deadline=deadline,
        )
        b64 = (kdl or {}).get("content") or ""
        if b64:
            try:
                raw = base64.b64decode(b64).decode("utf-8", "replace")
                if raw:
                    return ("kugou", raw, best_sc, False)
            except Exception:
                continue
    return None


def _build_lyrics_result(
    source: str,
    raw_synced: str,
    plain_raw: str,
    position: float | None,
    instrumental: bool = False,
) -> dict[str, Any]:
    parsed, canonical_lrc, detected_inst = sanitize_and_parse_lrc(raw_synced)
    if instrumental or detected_inst:
        return {
            "source": source,
            "has_synced": False,
            "instrumental": True,
            "synced_lyrics": "",
            "synced_window": "",
            "lyrics_excerpt": "",
        }
    synced_window = ""
    lyrics_excerpt = ""
    if parsed:
        if position is not None and position >= 0:
            cur_idx = 0
            for idx, (ts, _txt) in enumerate(parsed):
                if ts <= position + 0.5:
                    cur_idx = idx
                else:
                    break
            lo = max(0, cur_idx - 2)
            hi = min(len(parsed), cur_idx + 4)
            win_lines = []
            for idx in range(lo, hi):
                ts, txt = parsed[idx]
                mark = "▶" if idx == cur_idx else " "
                win_lines.append(f"{mark} [{fmt_mmss(ts)}] {txt}")
            synced_window = "\n".join(win_lines)
        lyrics_excerpt = build_lyrics_excerpt([txt for _, txt in parsed if txt])
    elif plain_raw:
        lyrics_excerpt = build_lyrics_excerpt(plain_raw.splitlines())

    return {
        "source": source,
        "has_synced": bool(parsed),
        "instrumental": False,
        "synced_lyrics": canonical_lrc,
        "synced_window": synced_window,
        "lyrics_excerpt": lyrics_excerpt,
    }


def fetch_lrclib(
    title: str,
    artist: str,
    album: str = "",
    duration: float | None = None,
    position: float | None = None,
    embedded_lyrics: str = "",
    track_path: str = "",
) -> dict[str, Any]:
    """Unified multi-source lyrics fetcher (local `.lrcx`/`.lrc` + QQ / NetEase / Kugou / LRCLIB)."""
    cleaned_title, cleaned_artist, pairs = clean_music_query(title, artist)

    # 1. Local `.lrcx` / `.lrc` (audio sidecar + 灵动歌词 Dynamic Lyrics + LyricsX) — highest priority
    # so per-song user choices & `[offset:±ms]` adjustments always override embedded tags or online defaults.
    local_raw, local_src, local_path, local_mtime = find_local_lrc_file(
        title, artist, cleaned_title, cleaned_artist, track_path
    )
    if local_raw:
        res = _build_lyrics_result(local_src, local_raw, "", position)
        if res["has_synced"] or res["instrumental"]:
            res["local_path"] = local_path
            res["local_mtime"] = local_mtime
            return res

    # 2. Embedded synced lyrics in Apple Music track tag.
    if embedded_lyrics.strip() and _LRC_TIME_RE.search(embedded_lyrics):
        return _build_lyrics_result("embedded", embedded_lyrics, "", position)

    if not pairs:
        return _build_lyrics_result("embedded" if embedded_lyrics.strip() else "none", "", embedded_lyrics.strip(), position)

    # 3. Concurrent 4-provider online search (LyricsKit / 灵动歌词 / dsh-pet-indesktop parity).
    is_jp = _has_kana(f"{title} {artist}")
    source_bonus = (
        {"lrclib": 6.0, "netease": 4.0, "qq": 2.0, "kugou": 0.0}
        if is_jp
        else {"qq": 6.0, "netease": 4.0, "kugou": 2.0, "lrclib": 0.0}
    )

    deadline = time.monotonic() + 6.5
    candidates: list[tuple[float, str, str, bool]] = []
    with ThreadPoolExecutor(max_workers=4) as pool:
        futures = [
            pool.submit(_fetch_provider_lrclib, pairs, album, duration, deadline),
            pool.submit(_fetch_provider_qq, pairs, duration, deadline),
            pool.submit(_fetch_provider_netease, pairs, duration, deadline),
            pool.submit(_fetch_provider_kugou, pairs, duration, deadline),
        ]
        try:
            for fut in as_completed(futures, timeout=6.8):
                try:
                    hit = fut.result()
                except Exception:
                    continue
                if not hit:
                    continue
                src, raw, base_sc, is_inst = hit
                parsed, _, det_inst = sanitize_and_parse_lrc(raw)
                if is_inst or det_inst:
                    candidates.append((base_sc + source_bonus.get(src, 0.0) - 10.0, src, "", True))
                elif parsed:
                    candidates.append((base_sc + source_bonus.get(src, 0.0), src, raw, False))
        except Exception:
            pass

    if candidates:
        candidates.sort(key=lambda x: x[0], reverse=True)
        _, best_src, best_raw, best_inst = candidates[0]
        return _build_lyrics_result(best_src, best_raw, "", position, instrumental=best_inst)

    if embedded_lyrics.strip():
        return _build_lyrics_result("embedded", "", embedded_lyrics.strip(), position)
    return _build_lyrics_result("none", "", "", position)


def probe_metadata(audio_path: Path) -> dict[str, Any]:
    ffprobe = shutil.which("ffprobe") or "/opt/homebrew/bin/ffprobe"
    if not Path(ffprobe).exists():
        return {}
    cmd = [
        ffprobe,
        "-v",
        "quiet",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
        str(audio_path),
    ]
    try:
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=10)
        if proc.returncode != 0:
            return {}
        data = json.loads(proc.stdout or "{}")
    except Exception:
        return {}

    fmt = data.get("format") or {}
    tags_raw = fmt.get("tags") or {}
    tags = {str(k).lower(): str(v).strip() for k, v in tags_raw.items() if str(v).strip()}
    stream = next((s for s in (data.get("streams") or []) if s.get("codec_type") == "audio"), {})
    dur = float(fmt["duration"]) if fmt.get("duration") else None
    br = int(float(fmt["bit_rate"]) / 1000.0) if fmt.get("bit_rate") else None
    sr = int(stream["sample_rate"]) if stream.get("sample_rate") else None
    ch = int(stream["channels"]) if stream.get("channels") else None
    return {
        "duration_sec": round(dur, 2) if dur is not None else None,
        "duration_label": fmt_mmss(dur),
        "bit_rate_kbps": br,
        "sample_rate": sr,
        "channels": ch,
        "codec": stream.get("codec_name"),
        "tags": tags,
    }


def try_shazam_recognize(audio_path: Path) -> dict[str, Any] | None:
    try:
        import asyncio
        from shazamio import Shazam  # type: ignore
    except Exception:
        return None

    async def _run() -> Any:
        shazam = Shazam()
        return await asyncio.wait_for(shazam.recognize(str(audio_path)), timeout=10.0)

    try:
        res = asyncio.run(_run())
        track = (res or {}).get("track") if isinstance(res, dict) else None
        if not isinstance(track, dict):
            return None
        return {
            "title": track.get("title") or "",
            "artist": track.get("subtitle") or "",
            "genres": ((track.get("genres") or {}).get("primary") or ""),
        }
    except Exception:
        return None


def decode_audio_ffmpeg(audio_path: Path) -> tuple[Any, int] | tuple[None, None]:
    import numpy as np
    import soundfile as sf

    ffmpeg = shutil.which("ffmpeg") or "/opt/homebrew/bin/ffmpeg"
    if not Path(ffmpeg).exists():
        return None, None
    cmd = [
        ffmpeg,
        "-v",
        "error",
        "-i",
        str(audio_path),
        "-t",
        str(MAX_ANALYZE_SECS),
        "-f",
        "wav",
        "-acodec",
        "pcm_s16le",
        "-ar",
        str(SAMPLE_RATE),
        "-ac",
        "1",
        "pipe:1",
    ]
    proc = subprocess.run(cmd, capture_output=True, timeout=30)
    if proc.returncode != 0 or not proc.stdout:
        return None, None
    y, sr = sf.read(io.BytesIO(proc.stdout), dtype="float32")
    if y.ndim > 1:
        y = np.mean(y, axis=1)
    return y, int(sr)


def estimate_key(chroma_mean: Any) -> tuple[str, str, float]:
    import numpy as np

    vec = np.asarray(chroma_mean, dtype=np.float64)
    if vec.size != 12 or np.allclose(vec, 0):
        return "未知", "unknown", 0.0

    best_score = -2.0
    best_name = "C"
    best_mode = "major"
    maj = np.asarray(MAJOR_PROFILE, dtype=np.float64)
    minp = np.asarray(MINOR_PROFILE, dtype=np.float64)
    for idx in range(12):
        shifted = np.roll(vec, -idx)
        c_maj = float(np.corrcoef(shifted, maj)[0, 1])
        c_min = float(np.corrcoef(shifted, minp)[0, 1])
        if c_maj > best_score:
            best_score = c_maj
            best_name = f"{PITCH_NAMES[idx]} 大调"
            best_mode = "major"
        if c_min > best_score:
            best_score = c_min
            best_name = f"{PITCH_NAMES[idx]} 小调"
            best_mode = "minor"
    return best_name, best_mode, round(best_score, 3)


def analyze_mir(audio_path: Path, full_duration: float | None) -> dict[str, Any]:
    try:
        import numpy as np
        import scipy.signal
        if not hasattr(scipy.signal, "hann"):
            import scipy.signal.windows
            scipy.signal.hann = scipy.signal.windows.hann  # type: ignore[attr-defined]
        import librosa
    except Exception as exc:
        return {"available": False, "error": f"缺少 librosa/numpy（{exc}）"}

    y, sr = decode_audio_ffmpeg(audio_path)
    if y is None or sr is None:
        try:
            y, sr = librosa.load(str(audio_path), sr=SAMPLE_RATE, mono=True, duration=MAX_ANALYZE_SECS)
        except Exception as exc:
            return {"available": False, "error": f"音频解码失败：{exc}"}

    if y.size < sr:
        return {"available": False, "error": "音频过短，无法提取有效乐理特征"}

    analyzed_dur = float(y.size) / float(sr)
    total_dur = full_duration if full_duration and full_duration > analyzed_dur else analyzed_dur

    tempo_raw, _beats = librosa.beat.beat_track(y=y, sr=sr)
    bpm = float(np.asarray(tempo_raw).reshape(-1)[0]) if np.size(tempo_raw) else 0.0
    bpm_rounded = int(round(bpm)) if bpm > 0 else 0
    if bpm_rounded == 0:
        tempo_feel = "自由节奏（无明显拍点）"
    elif bpm_rounded < 80:
        tempo_feel = "慢板抒情"
    elif bpm_rounded < 105:
        tempo_feel = "舒缓中板"
    elif bpm_rounded < 130:
        tempo_feel = "轻快中速"
    else:
        tempo_feel = "动感明快"

    chroma = librosa.feature.chroma_cqt(y=y, sr=sr)
    key_label, key_mode, key_conf = estimate_key(np.mean(chroma, axis=1))

    y_harm, y_perc = librosa.effects.hpss(y)
    harm_e = float(np.sum(y_harm ** 2))
    perc_e = float(np.sum(y_perc ** 2))
    tot_hp = max(harm_e + perc_e, 1e-12)
    harm_ratio = round(harm_e / tot_hp, 3)
    perc_ratio = round(perc_e / tot_hp, 3)

    if perc_ratio < 0.12:
        rhythm_texture = "纯旋律 / 器乐主导（几乎无打击乐）"
    elif perc_ratio < 0.30:
        rhythm_texture = "旋律为主，伴随轻柔节奏铺垫"
    else:
        rhythm_texture = "鼓点与打击乐节奏鲜明"

    stft_pow = np.abs(librosa.stft(y, n_fft=2048, hop_length=512)) ** 2
    freqs = librosa.fft_frequencies(sr=sr, n_fft=2048)
    total_pow = float(np.sum(stft_pow)) + 1e-12
    bass_ratio = float(np.sum(stft_pow[freqs < 250])) / total_pow
    low_mid_ratio = float(np.sum(stft_pow[(freqs >= 250) & (freqs < 1000)])) / total_pow
    vocal_mid_ratio = float(np.sum(stft_pow[(freqs >= 1000) & (freqs < 4000)])) / total_pow
    high_ratio = float(np.sum(stft_pow[freqs >= 4000])) / total_pow

    centroid = float(np.mean(librosa.feature.spectral_centroid(y=y, sr=sr)))
    flatness = float(np.mean(librosa.feature.spectral_flatness(y=y)))
    rms_frames = librosa.feature.rms(y=y, hop_length=512)[0]
    rms_mean = float(np.mean(rms_frames)) + 1e-9
    rms_std = float(np.std(rms_frames))
    dynamic_span = round(rms_std / rms_mean, 2)

    # Intuitive arrangement / instrument timbre cues
    timbre_cues: list[str] = []
    if harm_ratio >= 0.85 and bass_ratio < 0.08 and (vocal_mid_ratio + high_ratio) > 0.55:
        timbre_cues.append("高音区清脆通透、低频极少，接近八音盒 / 钢片琴 / 清亮高音独奏质感")
    elif bass_ratio > 0.35 and perc_ratio >= 0.28:
        timbre_cues.append("低频厚度与鼓组支撑完整，呈现代流行 / 乐队编制质感")
    elif harm_ratio >= 0.75 and bass_ratio >= 0.15:
        timbre_cues.append("中低频温暖饱满、和声铺垫厚实，偏向抒情原声或弦乐/钢琴编配")
    else:
        timbre_cues.append("频段分布均衡，兼顾旋律线条与节奏律动")

    if centroid > 2600:
        timbre_cues.append("整体音色偏亮清透")
    elif centroid < 1500:
        timbre_cues.append("整体音色柔和偏暖暗")
    else:
        timbre_cues.append("整体明暗适中自然")

    if dynamic_span >= 0.55:
        timbre_cues.append("强弱对比和情绪起伏明显")
    elif dynamic_span <= 0.32:
        timbre_cues.append("整体音量平稳连贯，适合静静聆听或陪伴背景")

    # Vocal vs instrumental heuristic
    onset_env = librosa.onset.onset_strength(y=y, sr=sr)
    mfcc = librosa.feature.mfcc(y=y, sr=sr, n_mfcc=13)
    mfcc_var = float(np.mean(np.var(mfcc[1:6], axis=1)))
    if perc_ratio < 0.10 and bass_ratio < 0.08 and flatness < 0.015:
        vocal_hint = "大概率为纯音乐 / 器乐独奏（几乎无人声与鼓点）"
    elif (vocal_mid_ratio + low_mid_ratio) > 0.45 and mfcc_var > 220 and float(np.mean(onset_env)) > 0.8:
        vocal_hint = "人声或主奏旋律在前中频较活跃（可能含人声演唱）"
    else:
        vocal_hint = "以柔和伴奏或器乐合奏为主，或为轻声演唱"

    # 6-section energy & brightness timeline
    segments: list[dict[str, Any]] = []
    n_seg = 6
    seg_len = len(y) // n_seg
    seg_rms_vals: list[float] = []
    seg_cents: list[float] = []
    for idx in range(n_seg):
        chunk = y[idx * seg_len : (idx + 1) * seg_len if idx < n_seg - 1 else len(y)]
        e = float(np.sqrt(np.mean(chunk ** 2))) if chunk.size else 0.0
        c = float(np.mean(librosa.feature.spectral_centroid(y=chunk, sr=sr))) if chunk.size else 0.0
        seg_rms_vals.append(e)
        seg_cents.append(c)

    max_rms = max(seg_rms_vals) if seg_rms_vals else 1.0
    max_rms = max(max_rms, 1e-9)
    peak_idx = seg_rms_vals.index(max(seg_rms_vals)) if seg_rms_vals else 0

    for idx in range(n_seg):
        t0 = idx * (analyzed_dur / n_seg)
        t1 = (idx + 1) * (analyzed_dur / n_seg)
        rel = seg_rms_vals[idx] / max_rms
        if idx == peak_idx and rel >= 0.85:
            mood = "高潮/能量峰值段"
        elif rel < 0.45:
            mood = "轻柔/安静铺垫"
        elif rel < 0.72:
            mood = "平稳推进"
        else:
            mood = "情绪抬升/饱满段"
        segments.append({
            "range": f"{fmt_mmss(t0)}–{fmt_mmss(t1)}",
            "relative_energy": round(rel, 2),
            "centroid_hz": int(round(seg_cents[idx])),
            "mood": mood,
        })

    return {
        "available": True,
        "analyzed_seconds": round(analyzed_dur, 1),
        "total_seconds": round(total_dur, 1),
        "bpm": bpm_rounded,
        "tempo_feel": tempo_feel,
        "key": key_label,
        "mode": key_mode,
        "key_confidence": key_conf,
        "harmonic_ratio": harm_ratio,
        "percussive_ratio": perc_ratio,
        "rhythm_texture": rhythm_texture,
        "spectral_centroid_hz": int(round(centroid)),
        "dynamic_variation": dynamic_span,
        "bands": {
            "bass_lt250": round(bass_ratio * 100, 1),
            "low_mid_250_1k": round(low_mid_ratio * 100, 1),
            "vocal_mid_1k_4k": round(vocal_mid_ratio * 100, 1),
            "high_gt4k": round(high_ratio * 100, 1),
        },
        "timbre_summary": "；".join(timbre_cues),
        "vocal_hint": vocal_hint,
        "sections": segments,
        "climax_range": segments[peak_idx]["range"] if segments else "",
    }


def _parse_range_start(range_str: str) -> float | None:
    m = re.match(r"^\s*(\d+):(\d{2})", range_str or "")
    if not m:
        return None
    return int(m.group(1)) * 60.0 + int(m.group(2))


def build_gemini_audio_clip(
    audio_path: Path,
    total_dur: float | None,
    climax_range: str = "",
) -> bytes | None:
    """Encode a compact mono 16kHz 64kbps MP3 highlight clip (~<= 1 MB) for Gemini."""
    ffmpeg = shutil.which("ffmpeg") or "/opt/homebrew/bin/ffmpeg"
    if not Path(ffmpeg).exists():
        return None

    if total_dur is None or total_dur <= 135.0:
        cmd = [
            ffmpeg,
            "-v",
            "error",
            "-i",
            str(audio_path),
            "-t",
            "135",
            "-ac",
            "1",
            "-ar",
            "16000",
            "-b:a",
            "64k",
            "-f",
            "mp3",
            "pipe:1",
        ]
    else:
        c0 = _parse_range_start(climax_range)
        if c0 is None:
            c0 = max(45.0, total_dur * 0.45)
        c0 = min(max(42.0, c0), max(42.0, total_dur - 85.0))
        c1 = min(total_dur - 28.0, c0 + 55.0)
        e0 = max(c1 + 2.0, total_dur - 25.0)
        af = (
            f"aselect='between(t,5,40)+between(t,{c0:.1f},{c1:.1f})+between(t,{e0:.1f},{total_dur:.1f})',"
            "asetpts=N/SR/TB"
        )
        cmd = [
            ffmpeg,
            "-v",
            "error",
            "-i",
            str(audio_path),
            "-af",
            af,
            "-ac",
            "1",
            "-ar",
            "16000",
            "-b:a",
            "64k",
            "-f",
            "mp3",
            "pipe:1",
        ]

    try:
        proc = subprocess.run(cmd, capture_output=True, timeout=30)
        if proc.returncode == 0 and proc.stdout:
            return proc.stdout
    except Exception:
        return None
    return None


def analyze_with_gemini(
    audio_path: Path,
    model: str,
    api_key: str,
    title: str,
    artist: str,
    mir: dict[str, Any],
) -> dict[str, Any]:
    """Send a compact audio clip to the official Google Gemini generateContent API."""
    total_dur = mir.get("total_seconds") if isinstance(mir, dict) else None
    climax = mir.get("climax_range", "") if isinstance(mir, dict) else ""
    clip = build_gemini_audio_clip(audio_path, total_dur, climax)
    if not clip:
        return {"available": False, "error": "ffmpeg 音频压缩片段生成失败"}

    model_name = (model or "gemini-2.5-flash").strip() or "gemini-2.5-flash"
    b64 = base64.b64encode(clip).decode("ascii")

    hint_parts = []
    if title:
        hint_parts.append(f"曲名：{title}")
    if artist:
        hint_parts.append(f"艺人：{artist}")
    if isinstance(mir, dict) and mir.get("available"):
        hint_parts.append(f"估测 BPM：{mir.get('bpm')}，估测调性：{mir.get('key')}")
    hint_line = "；".join(hint_parts)

    prompt = (
        "你是一位对作曲、编曲、配器与人声非常敏感的音乐制作人（曾任 VOCALOID P 主）。"
        "请认真聆听这段音频片段，并结合听到的真实声音给出准确、细腻、具体、不编造的中文听感分析。\n"
        + (f"已知参考信息：{hint_line}\n" if hint_line else "")
        + "请严格输出一个 JSON 对象，包含以下 5 个字符串字段（每项 1–3 句简洁中文）：\n"
        "1. mood_atmosphere：整体情绪氛围、画面感与听感基调\n"
        "2. instrumentation：实际听到的主奏与伴奏乐器、音色质感与空间混响特点\n"
        "3. melody_and_vocal：旋律线条特点；若有人声请描述声线、唱腔与情绪表达，若为纯音乐则说明器乐表现力\n"
        "4. arrangement_progression：从前奏、主歌、副歌到尾奏的编曲层次变化与最抓耳的亮点\n"
        "5. lyrics_heard：若有人声且能听清代表性词句，摘录 1–3 句原词；若为纯音乐或听不清请返回空字符串 \"\"，绝不编造。"
    )

    body = {
        "contents": [
            {
                "role": "user",
                "parts": [
                    {"text": prompt},
                    {"inline_data": {"mime_type": "audio/mpeg", "data": b64}},
                ],
            }
        ],
        "generationConfig": {
            "responseMimeType": "application/json",
            "temperature": 0.4,
        },
    }

    url = f"https://generativelanguage.googleapis.com/v1beta/models/{urllib.parse.quote(model_name, safe='')}:generateContent"
    req = urllib.request.Request(
        url,
        data=json.dumps(body).encode("utf-8"),
        headers={
            "Content-Type": "application/json",
            "x-goog-api-key": api_key,
            "User-Agent": LRCLIB_USER_AGENT,
        },
        method="POST",
    )

    try:
        with urllib.request.urlopen(req, timeout=40.0) as resp:
            payload = json.loads(resp.read().decode("utf-8", "replace"))
    except urllib.error.HTTPError as err:
        detail = ""
        try:
            detail = err.read().decode("utf-8", "replace")[:180]
        except Exception:
            pass
        return {"available": False, "error": f"HTTP {err.code} {detail}".strip()}
    except Exception as exc:
        return {"available": False, "error": str(exc)[:180]}

    try:
        candidates = payload.get("candidates") or []
        parts = ((candidates[0].get("content") or {}).get("parts") or []) if candidates else []
        raw_text = "".join(str(p.get("text") or "") for p in parts).strip()
        if raw_text.startswith("```"):
            raw_text = re.sub(r"^```(?:json)?\s*", "", raw_text)
            raw_text = re.sub(r"\s*```$", "", raw_text)
        parsed = json.loads(raw_text)
        if not isinstance(parsed, dict):
            return {"available": False, "error": "Gemini 返回非 JSON 对象"}
        return {
            "available": True,
            "model": model_name,
            "mood_atmosphere": str(parsed.get("mood_atmosphere") or "").strip(),
            "instrumentation": str(parsed.get("instrumentation") or "").strip(),
            "melody_and_vocal": str(parsed.get("melody_and_vocal") or "").strip(),
            "arrangement_progression": str(parsed.get("arrangement_progression") or "").strip(),
            "lyrics_heard": str(parsed.get("lyrics_heard") or "").strip(),
        }
    except Exception as exc:
        return {"available": False, "error": f"解析 Gemini 响应失败：{exc}"}


def cmd_analyze(args: argparse.Namespace) -> dict[str, Any]:
    audio_path = Path(args.path).expanduser()
    if not audio_path.is_file():
        return {"ok": False, "error": f"找不到音频文件：{audio_path}"}

    cache_path = Path(args.cache).expanduser() if args.cache else None
    cache = load_cache(cache_path)
    key = file_cache_key(audio_path)
    gemini_key = os.environ.get("ASUMI_GEMINI_API_KEY", "").strip()
    gemini_model = (args.gemini_model or "gemini-2.5-flash").strip() or "gemini-2.5-flash"

    existing = cache["entries"].get(key)
    if existing and not args.refresh and isinstance(existing.get("mir"), dict):
        changed = False
        if gemini_key and not (existing.get("gemini") or {}).get("available"):
            existing["gemini"] = analyze_with_gemini(
                audio_path,
                gemini_model,
                gemini_key,
                str(existing.get("title") or ""),
                str(existing.get("artist") or ""),
                existing.get("mir") or {},
            )
            existing["updated_at"] = time.strftime("%Y-%m-%d %H:%M:%S")
            changed = True
        if args.note:
            append_note(existing, args.note)
            changed = True
        if changed:
            save_cache(cache_path, cache)
        return {**existing, "ok": True, "cached": not changed, "cache_key": key}

    meta = probe_metadata(audio_path)
    tags = meta.get("tags") or {}
    title = tags.get("title") or unicodedata.normalize("NFC", audio_path.stem)
    artist = tags.get("artist") or ""
    album = tags.get("album") or ""

    fingerprint = None
    if not artist or audio_path.stem.lower() == "unknown":
        fingerprint = try_shazam_recognize(audio_path)
        if fingerprint and fingerprint.get("title"):
            title = fingerprint["title"]
            artist = fingerprint.get("artist") or artist

    lyrics = {"source": "none", "has_synced": False, "synced_window": "", "lyrics_excerpt": ""}
    if title:
        lyrics = fetch_lrclib(
            title,
            artist,
            album=album,
            duration=meta.get("duration_sec"),
            embedded_lyrics=tags.get("lyrics", ""),
            track_path=str(audio_path),
        )

    mir = analyze_mir(audio_path, meta.get("duration_sec"))
    gemini = (
        analyze_with_gemini(audio_path, gemini_model, gemini_key, title, artist, mir)
        if gemini_key
        else None
    )

    notes = list(existing.get("notes", [])) if isinstance(existing, dict) else []
    entry: dict[str, Any] = {
        "cache_key": key,
        "file": unicodedata.normalize("NFC", audio_path.name),
        "title": unicodedata.normalize("NFC", title),
        "artist": artist,
        "album": album,
        "genre": tags.get("genre") or (fingerprint or {}).get("genres", ""),
        "metadata": {
            "duration_sec": meta.get("duration_sec"),
            "duration_label": meta.get("duration_label"),
            "bit_rate_kbps": meta.get("bit_rate_kbps"),
            "sample_rate": meta.get("sample_rate"),
            "channels": meta.get("channels"),
            "codec": meta.get("codec"),
        },
        "fingerprint": fingerprint,
        "lyrics": lyrics,
        "mir": mir,
        "gemini": gemini,
        "notes": notes,
        "updated_at": time.strftime("%Y-%m-%d %H:%M:%S"),
    }
    append_note(entry, args.note)
    cache["entries"][key] = entry
    save_cache(cache_path, cache)
    return {**entry, "ok": True, "cached": False}


def cmd_lyrics(args: argparse.Namespace) -> dict[str, Any]:
    title = unicodedata.normalize("NFC", args.title or "").strip()
    artist = unicodedata.normalize("NFC", args.artist or "").strip()
    album = unicodedata.normalize("NFC", args.album or "").strip()
    track_path = args.track_path or ""
    cache_path = Path(args.cache).expanduser() if args.cache else None
    cache = load_cache(cache_path) if cache_path else {"version": 1, "entries": {}}
    key = track_cache_key(title, artist)
    entry = cache["entries"].get(key) if isinstance(cache.get("entries"), dict) else None
    notes: list[str] = list(entry.get("notes") or []) if isinstance(entry, dict) else []
    cached_ver = int(entry.get("lyrics_v") or 0) if isinstance(entry, dict) else 0
    cached_synced = (entry.get("synced_lyrics") or "") if isinstance(entry, dict) else ""
    cached_inst = bool(entry.get("instrumental")) if isinstance(entry, dict) else False
    cached_local_path = str(entry.get("local_path") or "") if isinstance(entry, dict) else ""
    cached_local_mtime = int(entry.get("local_mtime") or 0) if isinstance(entry, dict) else 0

    cleaned_title, cleaned_artist, _ = clean_music_query(title, artist)
    local_raw, local_src, local_path, local_mtime = find_local_lrc_file(
        title, artist, cleaned_title, cleaned_artist, track_path
    )

    lyrics: dict[str, Any] | None = None
    save_needed = False

    if local_raw:
        if (
            not args.refresh
            and cached_ver >= LYRICS_CACHE_VERSION
            and cached_local_path == local_path
            and cached_local_mtime == local_mtime
            and (cached_synced or cached_inst)
        ):
            lyrics = _build_lyrics_result(
                local_src, cached_synced, "", args.position, instrumental=cached_inst
            )
            lyrics["local_path"] = local_path
            lyrics["local_mtime"] = local_mtime
        else:
            cand = _build_lyrics_result(local_src, local_raw, "", args.position)
            if cand["has_synced"] or cand["instrumental"]:
                cand["local_path"] = local_path
                cand["local_mtime"] = local_mtime
                lyrics = cand
                save_needed = True

    if lyrics is None:
        if (
            not args.refresh
            and cached_ver >= LYRICS_CACHE_VERSION
            and not cached_local_path
            and (cached_synced or cached_inst)
        ):
            lyrics = _build_lyrics_result(
                "cache", cached_synced, "", args.position, instrumental=cached_inst
            )
            lyrics["local_path"] = ""
            lyrics["local_mtime"] = 0
        else:
            lyrics = fetch_lrclib(
                title,
                artist,
                album=album,
                duration=args.duration,
                position=args.position,
                embedded_lyrics=args.embedded_lyrics or "",
                track_path=track_path,
            )
            lyrics.setdefault("local_path", "")
            lyrics.setdefault("local_mtime", 0)
            save_needed = bool(lyrics.get("synced_lyrics") or lyrics.get("instrumental"))

    if save_needed and cache_path and (lyrics.get("synced_lyrics") or lyrics.get("instrumental")):
        if not isinstance(entry, dict):
            entry = {"cache_key": key, "title": title, "artist": artist, "notes": notes}
            cache["entries"][key] = entry
        entry["synced_lyrics"] = lyrics.get("synced_lyrics") or ""
        entry["instrumental"] = bool(lyrics.get("instrumental"))
        entry["lyrics_source"] = lyrics.get("source") or ""
        entry["local_path"] = lyrics.get("local_path") or ""
        entry["local_mtime"] = int(lyrics.get("local_mtime") or 0)
        entry["lyrics_v"] = LYRICS_CACHE_VERSION
        entry["updated_at"] = time.strftime("%Y-%m-%d %H:%M:%S")
        save_cache(cache_path, cache)

    return {
        "ok": True,
        "title": title,
        "artist": artist,
        "album": album,
        "notes": notes,
        **lyrics,
    }


def cmd_note(args: argparse.Namespace) -> dict[str, Any]:
    cache_path = Path(args.cache).expanduser() if args.cache else None
    if not cache_path:
        return {"ok": False, "error": "未指定缓存文件"}
    note = (args.note or "").strip()
    if not note:
        return {"ok": False, "error": "note 不能为空"}
    cache = load_cache(cache_path)
    key, entry = find_entry_by_key_or_query(cache, args.key)
    append_note(entry, note)
    entry["updated_at"] = time.strftime("%Y-%m-%d %H:%M:%S")
    save_cache(cache_path, cache)
    return {"ok": True, "cache_key": key, "title": entry.get("title", args.key), "notes": entry.get("notes", [])}


def main() -> None:
    parser = argparse.ArgumentParser(description="Asumi local music analysis & lyrics helper")
    parser.add_argument("--mode", required=True, choices=["analyze", "lyrics", "note"])
    parser.add_argument("--path", default="")
    parser.add_argument("--cache", default="")
    parser.add_argument("--refresh", action="store_true")
    parser.add_argument("--note", default="")
    parser.add_argument("--title", default="")
    parser.add_argument("--artist", default="")
    parser.add_argument("--album", default="")
    parser.add_argument("--duration", type=float, default=None)
    parser.add_argument("--position", type=float, default=None)
    parser.add_argument("--embedded-lyrics", default="")
    parser.add_argument("--track-path", default="")
    parser.add_argument("--key", default="")
    parser.add_argument("--gemini-model", default="gemini-2.5-flash")
    args = parser.parse_args()

    if args.mode == "analyze":
        result = cmd_analyze(args)
    elif args.mode == "lyrics":
        result = cmd_lyrics(args)
    else:
        result = cmd_note(args)

    print(json.dumps(result, ensure_ascii=False))


if __name__ == "__main__":
    main()
