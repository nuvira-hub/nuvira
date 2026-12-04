// The tray icon's menu (tray.rs): Chat and Ask for support open their place in
// the window; the first time the close button sends the window to the icon, a
// notice says where the app went. Uses $, invoke and showSection from main.js,
// setSupportCollapsed from support.js.

window.__TAURI__.event.listen("tray", async (event) => {
  switch (event.payload) {
    case "chat":
      showSection("chat");
      break;
    case "support": {
      showSection("connect");
      setSupportCollapsed(false);
      $("sq-card").scrollIntoView({ block: "center" });
      $($("sq-name").value ? "sq-message" : "sq-name").focus();
      break;
    }
    case "close_notice":
      $("tray-notice-text").textContent = await invoke("tray_notice");
      $("tray-notice").classList.remove("hidden");
      $("tray-notice-ok").focus();
      break;
  }
});

$("tray-notice-ok").addEventListener("click", () => {
  $("tray-notice").classList.add("hidden");
  invoke("tray_hide").catch(console.error);
});
