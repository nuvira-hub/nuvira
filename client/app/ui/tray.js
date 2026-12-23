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

// A notification's link (invite.rs): nuvirahub://queue shows the support queue,
// nuvirahub://take/ID shows it and takes that request (connecting to the person
// asking), once the app is signed in and the server announces the queue (a few
// seconds after a cold start). Not signed in: the address book, to sign in; a
// request to take is still taken if that happens within 5 minutes.
async function openQueueFromLink() {
  const link = await invoke("take_queue_link");
  if (link == null) return;
  const queueShown = () => !$("nav-queue").classList.contains("hidden");
  const wait = async (seconds) => {
    for (let i = 0; i < seconds * 2 && !queueShown(); i++) await new Promise((r) => setTimeout(r, 500));
    return queueShown();
  };
  if (!(await wait(10))) {
    showSection("address-book");
    if (!link) return;
    showBookMessage(t("queue.sign_in_to_take"), true);
    if (!(await wait(300))) return;
  }
  $("nav-queue").click(); // as the menu does: shown, loaded and refreshed
  if (link) await takeRequest(link);
}

openQueueFromLink();
