"""Local offline voiceprint verification (3D-Speaker CAM++ via sherpa-onnx).

Privacy contract:
- Stores ONLY normalized numeric embedding vectors in ~/.local/share/qingyin/private/voiceprint.json (0600).
- Raw voice recordings are never persisted.
"""
from __future__ import annotations

import fcntl
import json
import os
from pathlib import Path
import sys
import tempfile
import uuid

import numpy as np

MODEL_FILENAME = '3dspeaker_speech_campplus_sv_zh-cn_16k-common.onnx'
DEFAULT_THRESHOLD = 0.55
MAX_SAMPLES = 8


def _data_root() -> Path:
    return Path(os.environ.get('XDG_DATA_HOME') or Path.home() / '.local/share') / 'qingyin'


def model_path() -> Path:
    return _data_root() / 'speaker' / MODEL_FILENAME


def profile_path() -> Path:
    return _data_root() / 'private' / 'voiceprint.json'


def model_installed() -> bool:
    p = model_path()
    return p.is_file() and p.stat().st_size > 1_000_000


def _normalize_vec(vec) -> np.ndarray:
    arr = np.asarray(vec, dtype=np.float32).reshape(-1)
    norm = float(np.linalg.norm(arr))
    if norm < 1e-12:
        return np.zeros_like(arr)
    return arr / norm


def load_profile(path=None) -> dict | None:
    p = Path(path or profile_path())
    if not p.is_file():
        return None
    try:
        data = json.loads(p.read_text(encoding='utf-8'))
        if data.get('version') != 1 or not data.get('samples') or not data.get('centroid'):
            return None
        return data
    except (OSError, ValueError):
        return None


def _save_profile(data: dict, path=None) -> None:
    p = Path(path or profile_path())
    p.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    os.chmod(p.parent, 0o700)
    with p.with_suffix('.lock').open('a') as lock:
        os.chmod(lock.name, 0o600)
        fcntl.flock(lock, fcntl.LOCK_EX)
        with tempfile.NamedTemporaryFile(mode='w', dir=p.parent, delete=False, encoding='utf-8') as tmp:
            json.dump(data, tmp, ensure_ascii=False, indent=2)
            tmp.flush()
            os.fsync(tmp.fileno())
            tmp_name = tmp.name
        os.chmod(tmp_name, 0o600)
        os.replace(tmp_name, p)


def clear_profile(path=None) -> None:
    p = Path(path or profile_path())
    p.unlink(missing_ok=True)


def profile_summary(path=None) -> dict:
    prof = load_profile(path)
    samples = prof.get('samples', []) if prof else []
    total_dur = round(sum(float(s.get('duration', 0.0)) for s in samples), 1)
    return {
        'model_installed': model_installed(),
        'enrolled': bool(samples),
        'count': len(samples),
        'total_duration': total_dur,
    }


def build_extractor(mpath=None):
    p = Path(mpath or model_path())
    if not p.is_file():
        return None
    try:
        import sherpa_onnx
        cfg = sherpa_onnx.SpeakerEmbeddingExtractorConfig(
            model=str(p),
            num_threads=2,
            debug=False,
            provider='cpu',
        )
        if not cfg.validate():
            return None
        return sherpa_onnx.SpeakerEmbeddingExtractor(cfg)
    except Exception as exc:
        print(f'声纹模型加载跳过：{exc}', file=sys.stderr, flush=True)
        return None


def extract_embedding(samples: np.ndarray, extractor, rate: int = 16000) -> np.ndarray | None:
    if extractor is None or samples is None or len(samples) < int(rate * 0.2):
        return None
    audio = np.asarray(samples, dtype=np.float32)
    stream = extractor.create_stream()
    stream.accept_waveform(rate, audio)
    stream.input_finished()
    if not extractor.is_ready(stream):
        return None
    emb = extractor.compute(stream)
    vec = _normalize_vec(emb)
    if float(np.linalg.norm(vec)) < 1e-6:
        return None
    return vec


def similarity(embedding: np.ndarray, profile: dict) -> float:
    """Blended cosine similarity against centroid and enrolled sample bank."""
    if embedding is None or not profile:
        return 0.0
    emb = _normalize_vec(embedding)
    centroid = _normalize_vec(profile['centroid'])
    if emb.shape != centroid.shape:
        return 0.0
    c_score = float(np.dot(emb, centroid))
    sample_vecs = [_normalize_vec(s['vector']) for s in profile.get('samples', []) if 'vector' in s]
    if not sample_vecs:
        return c_score
    best = max(float(np.dot(emb, sv)) for sv in sample_vecs if sv.shape == emb.shape)
    return 0.65 * c_score + 0.35 * best


def add_sample(embedding: np.ndarray, duration: float, path=None) -> dict:
    """Append a normalized voiceprint embedding (never raw audio) and recompute centroid."""
    emb = _normalize_vec(embedding)
    if float(np.linalg.norm(emb)) < 1e-6:
        raise ValueError('提取的声纹特征无效')
    existing = load_profile(path)
    consistency = similarity(emb, existing) if existing else 1.0
    samples = list(existing['samples']) if existing else []
    samples.append({
        'id': uuid.uuid4().hex[:12],
        'duration': round(float(duration), 2),
        'vector': [round(float(x), 6) for x in emb.tolist()],
    })
    if len(samples) > MAX_SAMPLES:
        samples = samples[-MAX_SAMPLES:]
    mat = np.stack([_normalize_vec(s['vector']) for s in samples], axis=0)
    centroid = _normalize_vec(np.mean(mat, axis=0))
    data = {
        'version': 1,
        'model': MODEL_FILENAME,
        'dim': int(len(centroid)),
        'samples': samples,
        'centroid': [round(float(x), 6) for x in centroid.tolist()],
    }
    _save_profile(data, path)
    return {
        'ok': True,
        'count': len(samples),
        'duration': round(float(duration), 2),
        'consistency': round(float(consistency), 3),
    }


def _detect_speech_spans(samples: np.ndarray, vad=None, rate: int = 16000) -> list[tuple[int, int]]:
    """Return raw (start, end) speech spans using Silero VAD or RMS energy fallback."""
    if len(samples) == 0:
        return []
    if vad is not None:
        try:
            vad.reset()
            win = 512
            spans = []
            for start in range(0, len(samples), win):
                chunk = samples[start:start + win]
                if len(chunk) < win:
                    padded = np.zeros(win, dtype=np.float32)
                    padded[:len(chunk)] = chunk
                    chunk = padded
                vad.accept_waveform(chunk)
                while not vad.empty():
                    seg = vad.front
                    spans.append((seg.start, min(len(samples), seg.start + len(seg.samples))))
                    vad.pop()
            vad.flush()
            while not vad.empty():
                seg = vad.front
                spans.append((seg.start, min(len(samples), seg.start + len(seg.samples))))
                vad.pop()
            if spans:
                return spans
        except Exception:
            pass

    # Lightweight RMS voiced-span detector fallback.
    frame = int(rate * 0.02)
    n_frames = len(samples) // frame
    if n_frames <= 0:
        return [(0, len(samples))]
    blocks = samples[:n_frames * frame].reshape(n_frames, frame)
    rms = np.sqrt(np.mean(blocks * blocks, axis=1))
    peak = float(np.max(rms)) if len(rms) else 0.0
    if peak < 0.005:
        return []
    thresh = max(0.006, peak * 0.08)
    voiced = rms >= thresh
    spans = []
    gap_limit = 18  # 360ms
    in_seg = False
    seg_start = 0
    quiet = 0
    for idx, is_v in enumerate(voiced):
        if is_v:
            if not in_seg:
                in_seg = True
                seg_start = idx
            quiet = 0
        elif in_seg:
            quiet += 1
            if quiet >= gap_limit:
                end_idx = idx - quiet + 1
                if end_idx > seg_start:
                    spans.append((seg_start * frame, end_idx * frame))
                in_seg = False
                quiet = 0
    if in_seg:
        spans.append((seg_start * frame, n_frames * frame))
    return spans


def _window_span(start: int, end: int, rate: int = 16000) -> list[tuple[int, int, bool]]:
    """Split long continuous speech (>2.6s) into overlapping 1.8s windows to isolate speaker switches."""
    length = end - start
    max_single = int(rate * 2.6)
    if length <= max_single:
        return [(start, end, False)]
    win = int(rate * 1.8)
    hop = int(rate * 0.9)
    windows = []
    pos = start
    while pos + win < end:
        windows.append((pos, pos + win, True))
        pos += hop
    tail_start = max(start, end - win)
    if not windows or tail_start > windows[-1][0]:
        windows.append((tail_start, end, True))
    return windows


def _effective_threshold(base_threshold: float, duration_sec: float) -> float:
    if duration_sec < 0.45:
        return max(0.28, base_threshold - 0.14)
    if duration_sec < 0.80:
        return max(0.34, base_threshold - 0.08)
    return base_threshold


def filter_audio(samples: np.ndarray, extractor, profile: dict, threshold: float = DEFAULT_THRESHOLD,
                 vad=None, rate: int = 16000) -> tuple[np.ndarray, dict]:
    """Keep only speech segments matching the enrolled voiceprint; drop non-owner segments."""
    if extractor is None or not profile or samples is None or len(samples) == 0:
        return samples, {'checked': False, 'kept_segments': 0, 'total_segments': 0, 'max_score': 0.0, 'rejected': False}

    spans = _detect_speech_spans(samples, vad=vad, rate=rate)
    if not spans:
        return samples, {'checked': False, 'kept_segments': 0, 'total_segments': 0, 'max_score': 0.0, 'rejected': False}

    candidates = []
    for s, e in spans:
        candidates.extend(_window_span(s, e, rate=rate))

    kept = []
    max_score = -1.0
    for ws, we, from_split in candidates:
        seg_audio = samples[ws:we]
        dur = len(seg_audio) / rate
        emb = extract_embedding(seg_audio, extractor, rate=rate)
        if emb is None:
            continue
        score = similarity(emb, profile)
        if score > max_score:
            max_score = score
        if score >= _effective_threshold(threshold, dur):
            pad = int(rate * (0.06 if from_split else 0.16))
            kept.append((max(0, ws - pad), min(len(samples), we + pad)))

    if not kept:
        return np.zeros(0, dtype=np.float32), {
            'checked': True,
            'kept_segments': 0,
            'total_segments': len(candidates),
            'max_score': round(max(0.0, max_score), 3),
            'rejected': True,
        }

    # Merge overlapping or closely adjacent kept intervals.
    kept.sort()
    merged = [kept[0]]
    merge_gap = int(rate * 0.35)
    for s, e in kept[1:]:
        if s <= merged[-1][1] + merge_gap:
            merged[-1] = (merged[-1][0], max(merged[-1][1], e))
        else:
            merged.append((s, e))

    spacer = np.zeros(int(rate * 0.18), dtype=np.float32)
    parts = []
    for idx, (s, e) in enumerate(merged):
        if idx > 0:
            parts.append(spacer)
        parts.append(samples[s:e])
    filtered = np.concatenate(parts)
    return filtered, {
        'checked': True,
        'kept_segments': len(merged),
        'total_segments': len(candidates),
        'max_score': round(max(0.0, max_score), 3),
        'rejected': False,
    }


def _load_voiced_wav(wav_path: Path) -> tuple[np.ndarray, float]:
    from audio_io import load_audio
    import sherpa_engine

    samples = load_audio(wav_path)
    if len(samples) == 0:
        return np.zeros(0, dtype=np.float32), 0.0
    vad = sherpa_engine.build_vad()
    spans = _detect_speech_spans(samples, vad=vad, rate=16000)
    if not spans:
        return np.zeros(0, dtype=np.float32), 0.0
    voiced = np.concatenate([samples[s:e] for s, e in spans])
    return voiced, len(voiced) / 16000.0


def enroll_wav(wav_path, extractor=None, path=None) -> dict:
    voiced, dur = _load_voiced_wav(Path(wav_path))
    if dur < 1.0:
        return {'ok': False, 'error': f'有效人声太短（仅 {dur:.1f} 秒，需至少 1.0 秒），请靠近麦克风正常说完一句'}
    ext = extractor or build_extractor()
    if ext is None:
        return {'ok': False, 'error': '未安装中文声纹模型，请先下载 3D-Speaker 声纹模型'}
    emb = extract_embedding(voiced, ext, rate=16000)
    if emb is None:
        return {'ok': False, 'error': '无法提取声纹特征，请检查麦克风音量后重试'}
    return add_sample(emb, dur, path=path)


def verify_wav(wav_path, threshold: float = DEFAULT_THRESHOLD, extractor=None, path=None) -> dict:
    prof = load_profile(path)
    if not prof:
        return {'ok': False, 'error': '尚未录入本人声纹'}
    voiced, dur = _load_voiced_wav(Path(wav_path))
    if dur < 0.3:
        return {'ok': False, 'error': '未检测到有效人声，请检查麦克风'}
    ext = extractor or build_extractor()
    if ext is None:
        return {'ok': False, 'error': '未安装中文声纹模型'}
    emb = extract_embedding(voiced, ext, rate=16000)
    if emb is None:
        return {'ok': False, 'error': '无法提取测试音频声纹'}
    score = similarity(emb, prof)
    eff = _effective_threshold(threshold, dur)
    return {
        'ok': True,
        'matched': score >= eff,
        'score': round(float(score), 3),
        'threshold': round(float(threshold), 2),
        'effective_threshold': round(float(eff), 2),
        'duration': round(float(dur), 2),
    }


def _main():
    cmd = sys.argv[1] if len(sys.argv) > 1 else 'status'
    if cmd == 'status':
        print(json.dumps(profile_summary(), ensure_ascii=False))
    elif cmd == 'enroll' and len(sys.argv) >= 3:
        print(json.dumps(enroll_wav(sys.argv[2]), ensure_ascii=False))
    elif cmd == 'verify' and len(sys.argv) >= 3:
        thresh = float(sys.argv[3]) if len(sys.argv) >= 4 else DEFAULT_THRESHOLD
        print(json.dumps(verify_wav(sys.argv[2], threshold=thresh), ensure_ascii=False))
    elif cmd == 'clear':
        clear_profile()
        print(json.dumps({'ok': True}, ensure_ascii=False))
    else:
        print(json.dumps({'ok': False, 'error': '用法：speaker.py status|enroll <wav>|verify <wav> [thresh]|clear'}, ensure_ascii=False))
        sys.exit(2)


if __name__ == '__main__':
    _main()
