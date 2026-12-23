// Notifications of the support queue (NuviraHub Pro, feature "pro.notify"): the
// signed-in technician sets where they are told of a new request (e-mail, ntfy,
// Telegram) and turns on the notifications of every request; the requests of
// their own invitations reach them anyway on the channels set. Opened from the
// Address book's account line.

let notifySettings = null;
let notifyPoll = null;

function renderNotifyLink(state, account) {
  const offered = Boolean(account) && (state?.features ?? []).includes("pro.notify");
  $("address-book-notify").classList.toggle("hidden", !offered);
  $("address-book-notify-sep").classList.toggle("hidden", !offered);
  if (!offered && !$("notify-dialog").classList.contains("hidden")) closeNotify();
}

function notifyMessage(text, ok = false) {
  const box = $("notify-message");
  box.textContent = text ?? "";
  box.classList.toggle("ok", ok);
  box.classList.toggle("hidden", !text);
}

function fillNotify(s, keepInputs = false) {
  notifySettings = s;
  if (!keepInputs) {
    $("notify-on").checked = s.on_requests;
    $("notify-email").value = s.email;
    $("notify-ntfy").value = s.ntfy_url;
  }
  $("notify-email").disabled = !s.email_available && !s.email;
  $("notify-email-off").classList.toggle("hidden", s.email_available);
  const linked = Boolean(s.telegram_chat);
  $("notify-telegram-state").textContent = linked
    ? t("notify.telegram_linked", { chat: s.telegram_chat })
    : t(s.telegram_available ? "notify.telegram_none" : "notify.telegram_off");
  $("notify-telegram-link").classList.toggle("hidden", linked || !s.telegram_available);
  $("notify-telegram-unlink").classList.toggle("hidden", !linked);
  $("notify-last").textContent = s.last_error
    ? t("notify.last_failed", { error: s.last_error })
    : s.last_sent
      ? t("notify.last_ok", { when: new Date(s.last_sent * 1000).toLocaleString() })
      : "";
}

async function openNotify() {
  notifyMessage(null);
  try {
    fillNotify(await invoke("notify_get"));
  } catch (err) {
    notifyMessage(msg(String(err)));
  }
  $("notify-dialog").classList.remove("hidden");
  $("notify-on").focus();
}

function closeNotify() {
  clearInterval(notifyPoll);
  notifyPoll = null;
  $("notify-dialog").classList.add("hidden");
}

async function saveNotify(unlinkTelegram = false) {
  return invoke("notify_save", {
    onRequests: $("notify-on").checked,
    email: $("notify-email").value.trim(),
    ntfyUrl: $("notify-ntfy").value.trim(),
    unlinkTelegram,
  });
}

$("address-book-notify").addEventListener("click", openNotify);
$("notify-cancel").addEventListener("click", closeNotify);

$("notify-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  try {
    fillNotify(await saveNotify());
    closeNotify();
  } catch (err) {
    notifyMessage(msg(String(err)));
  }
});

// channelName shows a channel the server names ("email", or "email: why") in the UI's language.
function channelName(s) {
  const [kind, ...why] = s.split(": ");
  const name = { email: t("notify.kind_email"), ntfy: "ntfy", telegram: "Telegram" }[kind] || kind;
  return why.length ? `${name}: ${why.join(": ")}` : name;
}

// Test: saves first (what is typed is what is tried), then sends on every channel.
$("notify-test").addEventListener("click", async () => {
  notifyMessage(null);
  try {
    fillNotify(await saveNotify());
    const r = await invoke("notify_test");
    if (r.failed.length) notifyMessage(t("notify.test_failed", { error: r.failed.map(channelName).join("; ") }));
    else notifyMessage(t("notify.test_sent", { channels: r.sent.map(channelName).join(", ") }), true);
    fillNotify(await invoke("notify_get"), true);
  } catch (err) {
    notifyMessage(msg(String(err)));
  }
});

// Telegram: the server's bot opens with a one-time code; the dialog looks again
// every 3 seconds (for 10 minutes) until the chat is linked.
$("notify-telegram-link").addEventListener("click", async () => {
  notifyMessage(null);
  try {
    fillNotify(await saveNotify(), true);
    await invoke("notify_telegram_link");
    notifyMessage(t("notify.telegram_opened"), true);
  } catch (err) {
    notifyMessage(msg(String(err)));
    return;
  }
  clearInterval(notifyPoll);
  const until = Date.now() + 10 * 60 * 1000;
  notifyPoll = setInterval(async () => {
    if (Date.now() > until || $("notify-dialog").classList.contains("hidden")) {
      clearInterval(notifyPoll);
      return;
    }
    try {
      const s = await invoke("notify_get");
      if (s.telegram_chat) {
        clearInterval(notifyPoll);
        fillNotify(s, true);
        notifyMessage(t("notify.telegram_done"), true);
      }
    } catch {
      // Tried again at the next round.
    }
  }, 3000);
});

$("notify-telegram-unlink").addEventListener("click", async () => {
  notifyMessage(null);
  try {
    fillNotify(await saveNotify(true), true);
  } catch (err) {
    notifyMessage(msg(String(err)));
  }
});
