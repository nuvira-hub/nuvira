// Error reports (error_reports.rs): the two switches of the settings, locked when
// an administrator decides, the buttons to see and delete the unsent reports,
// and the question at the first start (macOS, Linux). Uses $, t and invoke from
// main.js.

let errorReportsAsked = false;

function renderErrorReports(state) {
  const r = state.error_reports;
  if (!r) return;
  $("error-reports-send").checked = r.send;
  $("error-reports-send").disabled = r.send_locked;
  $("error-reports-project").checked = r.project;
  // The developers' copy only with sending on, unless an administrator decides it.
  $("error-reports-project").disabled = r.project_locked || (!r.send && !r.project);
  $("error-reports-locked").classList.toggle("hidden", !(r.send_locked || r.project_locked));
  $("error-reports-unsent").classList.toggle("hidden", !r.unsent);
  $("error-reports-unsent").textContent = r.unsent ? t("settings.error_reports_unsent", { count: r.unsent }) : "";
  $("error-reports-delete").disabled = !r.unsent;
  if (r.ask && !errorReportsAsked) {
    errorReportsAsked = true;
    // What an administrator decided is shown as decided.
    $("error-reports-ask-send").checked = r.send;
    $("error-reports-ask-send").disabled = r.send_locked;
    $("error-reports-ask-project").checked = r.project;
    $("error-reports-ask-project").disabled = r.project_locked || !r.send;
    $("error-reports-ask").classList.remove("hidden");
    $("error-reports-ask-ok").focus();
  }
}

async function saveErrorReports(send, project) {
  try {
    await invoke("set_error_reports", { send, project });
  } catch (err) {
    console.error(err);
  }
}

$("error-reports-send").addEventListener("change", (e) => {
  saveErrorReports(e.target.checked, e.target.checked && $("error-reports-project").checked);
});

$("error-reports-project").addEventListener("change", (e) => {
  saveErrorReports($("error-reports-send").checked, e.target.checked);
});

$("error-reports-show").addEventListener("click", () => {
  invoke("open_crash_folder").catch(console.error);
});

$("error-reports-delete").addEventListener("click", () => {
  invoke("delete_unsent_reports").catch(console.error);
});

$("error-reports-ask-send").addEventListener("change", (e) => {
  $("error-reports-ask-project").disabled = !e.target.checked;
  if (!e.target.checked) $("error-reports-ask-project").checked = false;
});

$("error-reports-ask-ok").addEventListener("click", () => {
  $("error-reports-ask").classList.add("hidden");
  const send = $("error-reports-ask-send").checked;
  saveErrorReports(send, send && $("error-reports-ask-project").checked);
});

$("error-reports-ask-no").addEventListener("click", () => {
  $("error-reports-ask").classList.add("hidden");
  saveErrorReports(false, false);
});
