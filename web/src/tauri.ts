// Tauri 壳能力桥：依赖 withGlobalTauri 注入的全局 API，零 npm 依赖。
// 浏览器（开发/Web 部署）模式无这些全局量 → isTauri()=false，相关 UI 隐藏或降级。
//
// 注入事实（tauri 2.11 源码）：
// - window.__TAURI_INTERNALS__（初始化脚本,invoke 用）
// - window.__TAURI__（withGlobalTauri 全局 API,event.listen 等模块）
// 注意:window.__TAURI_EVENT__ 不存在(那是 @tauri-apps/api npm 包内部用的全局)。

type TauriEvent = {
  listen: (name: string, cb: (e: { payload: unknown }) => void) => Promise<() => void>;
};

function internals(): { invoke?: (cmd: string, args?: unknown) => Promise<unknown> } | null {
  const w = window as unknown as { __TAURI_INTERNALS__?: { invoke?: (cmd: string, args?: unknown) => Promise<unknown> } };
  return w.__TAURI_INTERNALS__ ?? null;
}

function eventApi(): TauriEvent | null {
  const w = window as unknown as { __TAURI__?: { event?: TauriEvent } };
  return w.__TAURI__?.event ?? null;
}

export const isTauri = () => internals() !== null;

export async function invoke<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  const i = internals();
  if (!i?.invoke) throw new Error("桌面壳能力不可用（需在 DataPivot.app 中使用）");
  return (await i.invoke(cmd, args)) as T;
}

/** 订阅壳侧事件（如 PTT 转写结果）；返回取消订阅函数。浏览器模式为 no-op。 */
export function listenTauri<T>(name: string, cb: (payload: T) => void): () => void {
  const ev = eventApi();
  if (!ev) return () => {};
  let cancelled = false;
  void ev.listen(name, (e) => {
    if (!cancelled) cb(e.payload as T);
  }).then((unlisten) => {
    if (cancelled) unlisten();
  });
  return () => {
    cancelled = true;
  };
}
