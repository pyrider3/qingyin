"""One session-scoped, offline-only Whisper model; JSON lines over stdin/stdout."""
import json, os, sys, subprocess
import numpy as np
from pathlib import Path
from audio_io import load_audio
from gpu_policy import prepare_cuda
from normalize import apply_alnum_hotwords, clean_fillers, clean_spacing, simplified, without_final_period
from punctuation import restore_isolated
import learning
import rime_dictionary
from prompt_budget import prepare
import sherpa_engine
import speaker
model_dir = Path(sys.argv[1])
device = sys.argv[2] if len(sys.argv) > 2 else "cuda"
if sherpa_engine.is_model(model_dir):
    sherpa_engine.serve(model_dir, run=subprocess.run)  # CPU only; never touches CUDA
    sys.exit(0)
try:
    if device == "cuda":
        gpu = prepare_cuda()
        print(f"识别显卡：{gpu['name']} · {gpu['uuid']} · 可用 {gpu['free']} MiB", file=sys.stderr, flush=True)
    from faster_whisper import WhisperModel
    model = WhisperModel(str(model_dir), device=device,
                         compute_type=sys.argv[3] if len(sys.argv) > 3 else ("float16" if device == "cuda" else "int8"),
                         local_files_only=True, cpu_threads=8)
except Exception as exc:
    print(f"模型加载失败：{exc}", file=sys.stderr, flush=True)
    print(json.dumps({"error": str(exc)}, ensure_ascii=False), flush=True)
    sys.exit(1)
print(json.dumps({"ready": True, "device": device}), flush=True)
spk_extractor = None
spk_checked_load = False
for line in sys.stdin:
    try:
        request = json.loads(line)
        samples = load_audio(request["path"], run=subprocess.run)
        if request.get('speaker_verify', False):
            prof = speaker.load_profile()
            if prof is not None:
                if not spk_checked_load:
                    spk_extractor = speaker.build_extractor()
                    spk_checked_load = True
                if spk_extractor is not None:
                    thresh = float(request.get('speaker_threshold', speaker.DEFAULT_THRESHOLD))
                    samples, spk_info = speaker.filter_audio(samples, spk_extractor, prof, threshold=thresh)
                    if spk_info['rejected']:
                        print(json.dumps({
                            "text": "",
                            "speaker_rejected": True,
                            "speaker_score": spk_info['max_score'],
                        }, ensure_ascii=False), flush=True)
                        continue
        vocabulary = {'rules': []}
        if request.get('learning', True):
            try:
                vocabulary = learning.load()
            except Exception as exc:
                print(f'个人词库读取失败，保留原识别：{exc}', file=sys.stderr, flush=True)
        hotwords = ', '.join(filter(None, [request.get('hotwords'), learning.hints(vocabulary)]))
        context = request.get('context', '')[-512:] if request.get('learning', True) else ''
        if request.get('rime_dictionary', True):
            try:
                dictionary_hints = rime_dictionary.hints(context)
                hotwords = ', '.join(filter(None, [hotwords, dictionary_hints]))
            except Exception as exc:
                print(f'雾凇词库读取失败，保留原识别：{exc}', file=sys.stderr, flush=True)
        context, hotwords = prepare(context, hotwords, model.hf_tokenizer)
        segments, info = model.transcribe(samples, language=None if request.get("language") == "auto" else request.get("language", "zh"),
                                         vad_filter=True,
                                         vad_parameters={"min_silence_duration_ms": 500, "speech_pad_ms": 400},
                                         beam_size=int(request.get("beam_size", 5)),
                                         temperature=(0.0, 0.2, 0.4),
                                         condition_on_previous_text=True,
                                         prompt_reset_on_temperature=0.3,
                                         hotwords=hotwords or None,
                                         initial_prompt=context or None)
        text = clean_spacing(simplified("".join(s.text for s in segments).strip()))
        text = apply_alnum_hotwords(text, sherpa_engine._split_phrases(request.get('hotwords', '')))
        text = learning.apply(text, vocabulary)
        if request.get('clean_fillers', False):
            text = clean_fillers(text)
        if request.get("punctuation", True):
            try:
                text = restore_isolated(text)
            except Exception as exc:
                # Keep the recognized words even if optional punctuation fails.
                print(f"补标点失败，保留原转写：{exc}", file=sys.stderr, flush=True)
        text = without_final_period(text)
        print(json.dumps({"text": text}, ensure_ascii=False), flush=True)
    except Exception as exc:
        print(f"转写失败：{exc}", file=sys.stderr, flush=True)
        print(json.dumps({"error": str(exc)}, ensure_ascii=False), flush=True)

    finally:
        # Residency retains weights only, not the last recording or input context.
        for key in ('request','audio','samples','vocabulary','hotwords','context','segments','info','text','line','dictionary_hints'):
            globals().pop(key, None)
