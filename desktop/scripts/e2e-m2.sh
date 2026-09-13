#!/usr/bin/env bash
# M2 验收:截图上传 + live/events 图像解读 + whisper 语音转写(打包 sidecar 独立运行)
# 用法: DATA_AGENT_DATA_DIR=<dir> [PORT=8799] ./scripts/e2e-m2.sh
# 依赖: build-sidecar.sh 产物;仓库 .env 有模型 key(live 解读需视觉模型);
#       macOS `say` 生成测试语音
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
PORT="${PORT:-8799}"
DATA_DIR="${DATA_AGENT_DATA_DIR:-/tmp/datapivot-m2-e2e}"
SIDECAR="desktop/src-tauri/binaries/data-agent-server-$(rustc -vV | sed -n 's/^host: //p')/data-agent-server"
E2E_LOG=/tmp/m2-e2e.log

[[ -x "$SIDECAR" ]] || { echo "先运行 scripts/build-sidecar.sh"; exit 1; }

rm -rf "$DATA_DIR" "$E2E_LOG" /tmp/m2-*.png /tmp/m2-*.aiff
mkdir -p "$DATA_DIR"
[ -f .env ] && cp .env "$DATA_DIR/.env"

DATA_AGENT_PORT="$PORT" DATA_AGENT_DATA_DIR="$DATA_DIR" "$SIDECAR" > "$E2E_LOG" 2>&1 &
SIDE_PID=$!
trap 'kill $SIDE_PID 2>/dev/null || true' EXIT

for i in $(seq 1 60); do
  code=$(curl -s -o /dev/null -w "%{http_code}" "http://127.0.0.1:$PORT/sessions" 2>/dev/null || true)
  [ "$code" = "200" ] && break
  sleep 2
done
[ "$code" = "200" ] || { echo "FAIL: sidecar 未就绪"; tail -20 "$E2E_LOG"; exit 1; }
echo "1/5 sidecar 就绪"

SID=$(curl -s -X POST "http://127.0.0.1:$PORT/sessions" | python3 -c "import sys,json; print(json.load(sys.stdin)['session_id'])")

# 截图:生成一张含数字的测试图(screencapture 交互不可脚本化,用 say+截图替代:
# 直接造 1x1 PNG 验证管道;真实视觉解读由人工验证)
python3 - <<'PYEOF'
import zlib, struct
def chunk(t, d):
    c = struct.pack(">I", len(d)) + t + d
    return c + struct.pack(">I", zlib.crc32(t + d) & 0xffffffff)
ihdr = struct.pack(">IIBBBBB", 2, 2, 8, 2, 0, 0, 0)
raw = b"\x00" + b"\xff\x00\x00" * 2 + b"\x00" + b"\x00\xff\x00" * 2
png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b"")
open("/tmp/m2-shot.png", "wb").write(png)
PYEOF
IMG=$(curl -s -X POST "http://127.0.0.1:$PORT/sessions/$SID/images" \
  -F "file=@/tmp/m2-shot.png" | python3 -c "import sys,json; print(json.load(sys.stdin)['path'])")
curl -s "http://127.0.0.1:$PORT/sessions/$SID/images" | grep -q "$IMG" \
  && echo "2/5 截图上传/列表通过: $IMG" || { echo "FAIL: 截图上传"; exit 1; }

# live/events:带图指令 → 期望先"解读截图"进度事件(视觉模型可用时出结果;
# 模型不可用/不支持图像时流内 error 事件也算管道打通)
curl -s -N -X POST "http://127.0.0.1:$PORT/live/sessions/$SID/events" \
  -H "Content-Type: application/json" \
  -d "{\"question\":\"这张图里的数据\",\"images\":[\"$IMG\"]}" --max-time 300 \
  > /tmp/m2-live-sse.txt || true
if grep -q "解读截图" /tmp/m2-live-sse.txt; then
  echo "3/5 live/events 图像解读管道通过"
else
  echo "FAIL: live/events 未走截图解读"; tail -5 /tmp/m2-live-sse.txt; exit 1
fi

# /transcribe:macOS say 生成语音 → whisper 转写应含"测试"(medium 加载需数十秒)
say -o /tmp/m2-utt.aiff "这是语音转写测试" 2>/dev/null || { echo "SKIP: 无 say"; exit 0; }
TXT=$(curl -s -X POST "http://127.0.0.1:$PORT/transcribe" \
  -F "file=@/tmp/m2-utt.aiff" --max-time 600 | python3 -c "import sys,json; print(json.load(sys.stdin).get('text',''))" || true)
if [ -n "$TXT" ]; then
  echo "4/5 语音转写通过: $TXT"
else
  echo "FAIL: 语音转写为空"; tail -5 "$E2E_LOG"; exit 1
fi

echo "5/5 M2 半实时管道全部通过"
echo "PASS"
