"use strict";
// The popup hands the password to the ATV player frames (extension pages);
// a frame showing a locked password video tries it.
const $ = (id) => document.getElementById(id);

async function showCount() {
  const n = await ATVKeys.rememberedCount();
  $("count").textContent = n ? `${n} video${n === 1 ? "" : "s"} remembered.` : "";
}

$("form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const password = $("password").value;
  if (!password) return;
  $("password").value = "";
  $("status").textContent = "Trying…";
  const answer = await chrome.runtime
    .sendMessage({ type: "atv-password", password, remember: $("remember").checked })
    .catch(() => null);
  $("status").textContent = answer?.text || "No locked ATV live video is waiting in this tab.";
  showCount();
});

$("forget").addEventListener("click", async () => {
  await ATVKeys.forgetAll();
  $("status").textContent = "Forgotten.";
  showCount();
});

showCount();
