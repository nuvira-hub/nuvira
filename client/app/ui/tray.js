// The tray icon's menu (tray.rs): Chat and Ask for support open their place in
// the window; the first time the close button sends the window to the icon, a
// notice says where the app went. Uses $, invoke and showSection from main.js,
// setSupportCollapsed from support.js. A notification's link opens the support queue.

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
    case "queue":
      openQueueFromLink();
      break;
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

// A notification's link (nuvirahub://queue, invite.rs): the support queue, once
// the app is signed in and the server announces it (a few seconds after a cold
// start); otherwise the address book, to sign in.
async function openQueueFromLink() {
  if (!(await invoke("take_queue_link"))) return;
  for (let i = 0; i < 20; i++) {
    if (!$("nav-queue").classList.contains("hidden")) {
      $("nav-queue").click(); // as the menu does: shown, loaded and refreshed
      return;
    }
    await new Promise((r) => setTimeout(r, 500));
  }
  showSection("address-book");
}
openQueueFromLink();
