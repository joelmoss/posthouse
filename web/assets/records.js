// The records page: copy buttons, and a re-check every 15 seconds while any
// record isn't right yet.
//
// Copy buttons name their text with command="--copy" commandfor="<id>"
// (Invoker Commands), with a click listener where the browser has none.
// The records section carries data-check, the address that checks the
// Domain and answers with the section alone, data-recheck while anything
// is still to find, data-stage and data-hold. A change of either reloads the
// page. Without this script, the page still works: "Check now" is a plain form.

const RECHECK_EVERY = 15_000;
const timers = new WeakMap();
let lastMessage = "";

function announce(region, message) {
  if (!region) return;
  // VoiceOver skips a message identical to the last one.
  if (message === lastMessage) message += "\u00A0";
  lastMessage = message;
  region.textContent = message;
}

function report(button, ok) {
  const tip = button.nextElementSibling;
  clearTimeout(timers.get(button));
  button.removeAttribute("data-copied");
  button.removeAttribute("data-failed");
  tip.textContent = "";
  void button.offsetWidth; // restart the animation
  button.setAttribute(ok ? "data-copied" : "data-failed", "");
  requestAnimationFrame(() => announce(tip, ok ? "Copied" : "Copy failed"));
  timers.set(
    button,
    setTimeout(() => {
      button.removeAttribute("data-copied");
      button.removeAttribute("data-failed");
      tip.textContent = "";
    }, 2000),
  );
}

async function copy(button, target) {
  const text = target.textContent.trim();
  if (!text) return;
  try {
    await navigator.clipboard.writeText(text);
    report(button, true);
  } catch {
    report(button, false);
  }
}

if ("CommandEvent" in window) {
  // Command events don't bubble: listen in the capture phase.
  document.addEventListener(
    "command",
    (event) => {
      if (event.command === "--copy") copy(event.source, event.target);
    },
    true,
  );
} else {
  document.addEventListener("click", (event) => {
    if (event.defaultPrevented) return;
    const button = event.target.closest('button[command="--copy"]');
    if (!button) return;
    const target = document.getElementById(button.getAttribute("commandfor"));
    if (target) copy(button, target);
  });
}

// Re-checking.

const status = document.querySelector("[data-records-status]");
// The stage the page was drawn at, and whether a person was looking at the
// Domain: its heading and notices depend on them.
const stage = section()?.dataset.stage;
const hold = section()?.dataset.hold;
let timer = null;
let checking = false;
let lastHtml = null;

function section() {
  return document.querySelector("[data-records]");
}

function schedule() {
  clearTimeout(timer);
  timer = null;
  const current = section();
  if (!current || !current.hasAttribute("data-recheck") || document.hidden) return;
  timer = setTimeout(recheck, RECHECK_EVERY);
}

async function recheck() {
  const current = section();
  if (!current || checking) return;
  checking = true;
  try {
    const response = await fetch(current.dataset.check, {
      method: "POST",
      credentials: "same-origin",
      headers: { accept: "text/html" },
    });
    if (response.redirected || response.url.endsWith("/sign-in")) {
      window.location.assign("/sign-in");
      return;
    }
    if (!response.ok) return;
    const html = await response.text();
    // Our own page's section, escaped by the server; parsing it runs no
    // script.
    const parsed = new DOMParser().parseFromString(html, "text/html");
    const fresh = parsed.querySelector("[data-records]");
    if (!fresh) return;
    // Nothing new: leave the section, and any selection, tip or focus in
    // it, alone.
    if (html === lastHtml) return;
    lastHtml = html;
    // A new stage, or a Domain now taken, listed or held, changes the rest of
    // the page too.
    const changed = fresh.dataset.stage !== stage || fresh.dataset.hold !== hold;
    if (fresh.hasAttribute("data-reload") || changed) {
      window.location.reload();
      return;
    }
    // Keep focus on the same control, where it was inside the section.
    const focused = document.activeElement;
    const focusId = current.contains(focused) ? focused.getAttribute("commandfor") : null;
    const before = current.dataset.summary;
    current.replaceWith(fresh);
    if (focusId) fresh.querySelector(`[commandfor="${CSS.escape(focusId)}"]`)?.focus();
    if (fresh.dataset.summary !== before) {
      announce(status, fresh.hasAttribute("data-recheck") ? fresh.dataset.summary : "Every record is found.");
    }
  } catch {
    // Offline, or the server is restarting: the next try may work.
  } finally {
    checking = false;
    schedule();
  }
}

document.addEventListener("visibilitychange", () => {
  if (document.hidden) {
    clearTimeout(timer);
    timer = null;
  } else {
    schedule();
  }
});

// The note that "Check now" came too soon belongs to that press: a reload
// shouldn't show it again.
const url = new URL(window.location.href);
if (url.searchParams.has("checked")) {
  url.searchParams.delete("checked");
  history.replaceState(history.state, "", url);
}

schedule();
