// 悬浮卡渲染：壳侧 show_card command 通过 eval 调用 window.renderCard(payload)
// 按钮事件在此绑定（CSP 禁内联 handler,必须走外部脚本）

const esc = (v) => {
  if (v === null || v === undefined) return '<span style="opacity:0.4">NULL</span>';
  return String(v).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]);
};

window.renderCard = (payload) => {
  const body = document.getElementById("body");
  const narration = (payload.narration || "").trim();
  const rows = payload.rows || [];
  const columns = payload.columns || [];
  const total = payload.total_rows ?? rows.length;
  const chart = payload.chart;

  let html = narration ? `<div class="narration">${esc(narration)}</div>` : "";
  if (chart) {
    // 图表仅显示规格摘要,完整渲染在展开后的主窗口
    html += `<div class="meta">📊 ${esc(chart.title || "图表")}（${esc(chart.type || "")}）</div>`;
  }
  if (columns.length > 0 && rows.length > 0) {
    html += "<table><thead><tr>" + columns.map((c) => `<th>${esc(c)}</th>`).join("") + "</tr></thead><tbody>";
    html += rows.map((r) => "<tr>" + (r || []).map((v) => `<td>${esc(v)}</td>`).join("") + "</tr>").join("");
    html += "</tbody></table>";
    html += `<div class="meta">共 ${total} 行${total > rows.length ? `（卡片仅显示前 ${rows.length} 行）` : ""}</div>`;
  } else if (!narration) {
    html += `<div class="empty">本次分析无表格结果</div>`;
  }
  body.innerHTML = html;
  body.scrollTop = 0;
};

document.getElementById("expand").addEventListener("click", () => {
  window.__TAURI_INTERNALS__.invoke("focus_main");
});
document.getElementById("dismiss").addEventListener("click", () => {
  window.__TAURI_INTERNALS__.invoke("hide_card");
});
