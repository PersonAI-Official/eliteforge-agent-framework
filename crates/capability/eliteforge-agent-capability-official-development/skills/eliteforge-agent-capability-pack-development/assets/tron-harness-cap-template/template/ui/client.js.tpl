// Tron native capability pack UI entrypoint: dynamically loaded by the host as an ES module.
// Reuse React from window.__TRON_UI_RUNTIME__.React; do not bundle a second copy of React.
// Export apply(ctx) and call ctx.slots.register(surfaceId, Component) to register components
// onto the surfaces declared in tron/surfaces.json.

function hostRuntime() {
  const runtime = window.__TRON_UI_RUNTIME__;
  if (!runtime || runtime.version !== 1 || !runtime.React) {
    throw new Error("Tron UI runtime v1 is required; load this module through the Tron capability UI loader");
  }
  return runtime;
}

function Overview({ ctx, locale, active }) {
  const React = hostRuntime().React;
  const [count, setCount] = React.useState(0);
  const [busy, setBusy] = React.useState(false);
  const [result, setResult] = React.useState("");
  const english = String(locale || ctx.locale || "").startsWith("en");
  // The page may stay mounted in the background under keepAlive; only the active page should push context into the conversation.
  const visible = active !== false;

  React.useEffect(() => {
    if (!visible) return;
    ctx.context.setPageContext({
      packId: ctx.packId,
      surfaceId: "overview",
      summary: english ? "Example capability overview" : "能力包示例概览",
      data: { count },
    });
    return () => ctx.context.setPageContext(null);
  }, [ctx, count, english, visible]);

  async function invokeExampleTool() {
    setBusy(true);
    try {
      const pack = encodeURIComponent(ctx.packId);
      const catalog = await ctx.api.request(`/api/v1/capabilities/packs/${pack}/tools`);
      const tools = (catalog && catalog.tools) || [];
      const tool = tools.find(item => item.callName === "__TOOL_NAME__" || String(item.callName || "").endsWith("__" + "__TOOL_NAME__")) || tools[0];
      if (!tool) {
        setResult(english ? "This pack currently exposes no tools." : "本包当前未暴露任何工具（请先在 http_tools、mcp 或 backend 中声明）。");
        return;
      }
      const response = await ctx.api.request(
        `/api/v1/capabilities/packs/${pack}/tools/${encodeURIComponent(tool.callName)}/invoke`,
        { method: "POST", body: { arguments: { message: "hello from the capability UI" } } },
      );
      const output = response && response.output !== undefined ? response.output : response;
      setResult(typeof output === "string" ? output : JSON.stringify(output, null, 2));
    } catch (error) {
      setResult(String(error && error.message ? error.message : error));
    } finally {
      setBusy(false);
    }
  }

  return React.createElement(
    "main",
    { className: "tron-cap-__PACK_SLUG__-page" },
    React.createElement("p", { className: "tron-cap-__PACK_SLUG__-eyebrow" }, "__PACK_ID__ · __RUNTIME__"),
    React.createElement("h1", null, english ? "Your capability pack is ready" : "能力包已就绪"),
    React.createElement(
      "p",
      null,
      english
        ? "Edit ui/client.js and tron/surfaces.json to build your own surfaces."
        : "编辑 ui/client.js 与 tron/surfaces.json，构建你的业务界面。",
    ),
    React.createElement(
      "div",
      { className: "tron-cap-__PACK_SLUG__-actions" },
      React.createElement(
        "button",
        { type: "button", onClick: () => setCount(value => value + 1) },
        english ? `Click count: ${count}` : `点击计数：${count}`,
      ),
      React.createElement(
        "button",
        { type: "button", disabled: busy, onClick: invokeExampleTool },
        busy ? (english ? "Calling..." : "调用中...") : (english ? "Call example tool" : "调用示例工具"),
      ),
    ),
    result ? React.createElement("pre", { className: "tron-cap-__PACK_SLUG__-result" }, result) : null,
    React.createElement(
      "p",
      { className: "tron-cap-__PACK_SLUG__-context" },
      `${ctx.packId} · ${locale || ctx.locale || ""} · ${ctx.workspaceCode || "-"}`,
    ),
  );
}

function TopbarAction({ ctx, locale }) {
  const React = hostRuntime().React;
  const english = String(locale || ctx.locale || "").startsWith("en");
  return React.createElement(
    "button",
    {
      type: "button",
      className: "tron-cap-__PACK_SLUG__-topbar",
      onClick: () => ctx.ui.toast(english ? "Hello from the capability pack" : "来自能力包的问候"),
    },
    english ? "Example action" : "示例操作",
  );
}

export function apply(ctx) {
  ctx.slots.register("overview", Overview);
  ctx.slots.register("topbar-action", TopbarAction);
}
