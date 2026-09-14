"""PTT 短语音转写适配器（M2 桌面）。

ADR-0002：assets/ 内部一个字符不改——模型缓存与转写逻辑放 adapters 层；
模型目录解析借用资产私有函数保持单一事实源（同仓库内借用，注明契约）。
"""

from __future__ import annotations

from functools import lru_cache
from pathlib import Path

from faster_whisper.audio import decode_audio

# 借用资产私有函数:路径解析规则(_MEIPASS/asr_models 或 仓库根/asr_models)
# 与音频解码保持与视频链同源;资产文件本身零改动。
from data_agent.assets.video.audio_transcribe import (  # noqa: E402
    _resolve_local_model,
    _to_simplified,
)


@lru_cache(maxsize=4)
def _cached_model(model: str):
    """进程级缓存已加载的本地模型:medium 权重 ~1.4GB 加载需数十秒,
    PTT 短语音必须复用实例(CPU + int8,与资产部署口径一致)。"""
    from faster_whisper import WhisperModel

    local_dir = _resolve_local_model(model)
    return WhisperModel(local_dir, device="cpu", compute_type="int8")


def warmup_asr(model: str = "medium") -> None:
    """后台预热:sidecar 启动后即加载模型,首个 PTT 转写免去数十秒等待。
    失败静默(目录缺失/低内存),首个转写请求再触发加载。"""
    try:
        _cached_model(model)
    except Exception:
        pass


def transcribe_utterance(path: str | Path, *, model: str = "medium") -> dict:
    """短语音转写(PTT 用):decode + vad_filter,返回 {text, language, duration_s}。

    与视频链同口径(medium 离线目录/自动语言检测/繁→简归一),但不做
    word 级时间戳(短语音无对齐需求,省算力)。
    """
    audio = decode_audio(str(path), sampling_rate=16000)
    m = _cached_model(model)
    segments, info = m.transcribe(
        audio,
        beam_size=5,
        vad_filter=True,
        condition_on_previous_text=False,
    )
    text = "".join(_to_simplified(s.text) for s in segments).strip()
    return {
        "text": text,
        "language": getattr(info, "language", None),
        "duration_s": round(len(audio) / 16000, 2),
    }
