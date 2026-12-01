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
import hashlib
import io
import json
import os
import re
import shutil
import subprocess
import time
import unicodedata
import urllib.parse
import urllib.request
import warnings
from pathlib import Path
from typing import Any

warnings.filterwarnings("ignore")

LRCLIB_USER_AGENT = "Asumi-Agent/0.1 (companion-music)"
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


def fetch_lrclib(
    title: str,
    artist: str,
    album: str = "",
    position: float | None = None,
    embedded_lyrics: str = "",
) -> dict[str, Any]:
    title = unicodedata.normalize("NFC", title or "").strip()
    artist = unicodedata.normalize("NFC", artist or "").strip()
    album = unicodedata.normalize("NFC", album or "").strip()

    item: dict[str, Any] | None = None
    source = "none"
    if title and artist:
        params: dict[str, str] = {"track_name": title, "artist_name": artist}
        if album:
            params["album_name"] = album
        try:
            url = f"https://lrclib.net/api/get?{urllib.parse.urlencode(params)}"
            candidate = http_get_json(url)
            if isinstance(candidate, dict) and (candidate.get("syncedLyrics") or candidate.get("plainLyrics")):
                item = candidate
                source = "lrclib"
        except Exception:
            item = None

        if item is None:
            try:
                q = urllib.parse.urlencode({"q": f"{title} {artist}"})
                results = http_get_json(f"https://lrclib.net/api/search?{q}")
                if isinstance(results, list):
                    for cand in results:
                        if isinstance(cand, dict) and (cand.get("syncedLyrics") or cand.get("plainLyrics")):
                            item = cand
                            source = "lrclib-search"
                            break
            except Exception:
                item = None

    synced_raw = (item or {}).get("syncedLyrics") or ""
    plain_raw = (item or {}).get("plainLyrics") or ""
    if not synced_raw and not plain_raw and embedded_lyrics.strip():
        plain_raw = embedded_lyrics.strip()
        source = "embedded"

    synced_window = ""
    lyrics_excerpt = ""
    if synced_raw:
        parsed = parse_lrc(synced_raw)
        if parsed and position is not None and position >= 0:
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
        lyrics_excerpt = build_lyrics_excerpt([txt for _, txt in parsed])
    elif plain_raw:
        lyrics_excerpt = build_lyrics_excerpt(plain_raw.splitlines())

    return {
        "source": source,
        "has_synced": bool(synced_raw),
        "synced_window": synced_window,
        "lyrics_excerpt": lyrics_excerpt,
    }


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
    if artist and title:
        lyrics = fetch_lrclib(title, artist, album=album, embedded_lyrics=tags.get("lyrics", ""))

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
    lyrics = fetch_lrclib(
        title,
        artist,
        album=album,
        position=args.position,
        embedded_lyrics=args.embedded_lyrics or "",
    )
    cache_path = Path(args.cache).expanduser() if args.cache else None
    notes: list[str] = []
    if cache_path:
        cache = load_cache(cache_path)
        key = track_cache_key(title, artist)
        entry = cache["entries"].get(key)
        if isinstance(entry, dict):
            notes = list(entry.get("notes") or [])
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
    parser.add_argument("--position", type=float, default=None)
    parser.add_argument("--embedded-lyrics", default="")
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
